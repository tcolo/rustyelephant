//! Parse analysis of SQL/JSON: transformJson...() of parse_expr.c and
//! parse_jsontable.c (PostgreSQL 19.0). See sqljson.rs.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use super::Transformer;
use crate::analyze::errpos;
use crate::ast::{Expr, Literal, Loc};
use crate::error::{PgError, PgResult, code};
use crate::nodes::*;
use crate::pg_err;
use crate::pgcat::parse_coerce::{CoercionContext, type_category};
use crate::pgcat::{BOOLOID, TEXTOID, UNKNOWNOID, format_type_be};
use crate::sqljson::*;
use crate::types::{DataType, Datum};
use std::sync::Arc;

const BYTEAOID: u32 = 17;
const NAMEOID: u32 = 19;
const INT4OID: u32 = 23;
const JSONOID: u32 = 114;
const JSONBOID: u32 = 3802;
const JSONPATHOID: u32 = 4072;
const F_CONVERT_FROM: u32 = 1714;
const F_CONVERT_TO: u32 = 1717;
const F_TO_JSON: u32 = 3176;
const F_TO_JSONB: u32 = 3787;

fn is_string(t: u32) -> bool {
    type_category(t) == 'S'
}

/// getJsonEncodingConst()
fn encoding_const(f: Format) -> Node {
    let e = if f.ty == FormatType::Default { Encoding::Utf8 } else { f.encoding };
    Node::Const { ty: NAMEOID, typmod: -1, value: Datum::Text(e.name().into()) }
}

fn call(funcid: u32, ret: u32, args: Vec<Node>) -> Node {
    Node::FuncExpr { funcid, ret, variadic: false, format: CoercionForm::ExplicitCall, args }
}

fn null_const(n: &Node) -> bool {
    matches!(n, Node::Const { value: Datum::Null, .. })
}

fn cannot_cast(from: u32, to: u32) -> PgError {
    PgError::new(code::CANNOT_COERCE, format!("cannot cast type {} to {}", format_type_be(from), format_type_be(to)))
}

/// ValidJsonBehaviorDefaultExpr()
fn valid_default(n: &Node) -> bool {
    match n {
        Node::Const { .. } | Node::FuncExpr { .. } | Node::OpExpr { .. } => true,
        Node::Bound { expr, .. } => matches!(expr, crate::plan::BExpr::Const(_)),
        Node::CoerceViaIO { arg, .. } | Node::CoerceToDomain { arg, .. } | Node::ArrayCoerceExpr { arg, .. } | Node::RelabelType { arg, .. } | Node::CollateExpr { arg, .. } => valid_default(arg),
        _ => false,
    }
}

impl Transformer<'_> {
    pub(super) fn transform_json(&mut self, e: &JsonExpr, loc: Loc) -> PgResult<Node> {
        let node = |n| Ok(Node::Json(Box::new(n)));
        match e {
            JsonExpr::Object { pairs, absent, unique, output } => {
                let mut args = Vec::new();
                for (k, v) in pairs {
                    args.push(self.transform_expr(k)?);
                    args.push(self.json_value("JSON_OBJECT()", v, FormatType::Default, 0, false)?);
                }
                let r = self.constructor_output(output, &args)?;
                self.json_ctor(CtorKind::Object, args, None, r, *unique, *absent, Format::default())
            }
            JsonExpr::Array { items, absent, output } => {
                let args = items.iter().map(|v| self.json_value("JSON_ARRAY()", v, FormatType::Default, 0, false)).collect::<PgResult<Vec<_>>>()?;
                let r = self.constructor_output(output, &args)?;
                self.json_ctor(CtorKind::Array, args, None, r, false, *absent, Format::default())
            }
            JsonExpr::ArrayQuery { query, format, absent, output, agg } => {
                // the query as it was written, for deparsing and its columns
                let mut args = Vec::new();
                if self.ps.deparsing() || !matches!(query.targets.as_slice(), [crate::ast::SelectItem::Expr { .. }]) {
                    let n = self.transform_expr(&Expr::ScalarSubquery(query.clone(), loc))?;
                    if self.ps.deparsing() {
                        args.push(n);
                    }
                }
                let sub = self.transform_expr(agg)?;
                let ty = expr_type(&sub);
                let Some(dt) = DataType::from_oid(ty) else { return Err(super::unsupported("this type")) };
                let empty = self.ps.input_literal("[]", &crate::syscat::apply_typmod(dt, expr_typmod(&sub)))?;
                let typmod = expr_typmod(&sub);
                let func = Node::CoalesceExpr { ty, args: vec![sub, Node::Const { ty, typmod, value: empty }] };
                let mut r = self.json_output(output, true)?;
                if r.ty == 0 {
                    r = Returning { ty, typmod: -1, format: Format::of(if ty == JSONBOID { FormatType::Jsonb } else { FormatType::Json }) };
                }
                self.json_ctor(CtorKind::ArrayQuery, args, Some(func), r, false, *absent, *format)
            }
            JsonExpr::Agg { call, object, absent, unique, output } => {
                let given = self.json_output(output, true)?;
                let mut jsonb = given.format.ty == FormatType::Jsonb;
                let mut n = self.json_agg(call, jsonb, *absent, *unique)?;
                let mut returning = given;
                if given.ty == 0 {
                    let args = match &n {
                        Node::Aggref { args, .. } | Node::WindowFunc { args, .. } => args.iter().any(|a| expr_type(a) == JSONBOID),
                        _ => false,
                    };
                    if args {
                        jsonb = true;
                        n = self.json_agg(call, true, *absent, *unique)?;
                    }
                    returning = Returning {
                        ty: if jsonb { JSONBOID } else { JSONOID },
                        typmod: -1,
                        format: Format::of(if jsonb { FormatType::Jsonb } else { FormatType::Json }),
                    };
                }
                self.json_ctor(if *object { CtorKind::ObjectAgg } else { CtorKind::ArrayAgg }, vec![], Some(n), returning, *unique, *absent, Format::default())
            }
            JsonExpr::AggValue { value, object } => self.json_value(if *object { "JSON_OBJECTAGG()" } else { "JSON_ARRAYAGG()" }, value, FormatType::Default, 0, false),
            JsonExpr::Parse { value, unique } => {
                let r = Returning { ty: JSONOID, typmod: -1, format: Format::of(FormatType::Json) };
                let arg = if *unique {
                    let (n, t) = self.json_parse_arg(&value.expr, value.format)?;
                    if t != TEXTOID {
                        return Err(errpos(PgError::new(code::DATATYPE_MISMATCH, "cannot use non-string types with WITH UNIQUE KEYS clause"), loc.get()));
                    }
                    n
                } else {
                    self.json_value("JSON()", value, FormatType::Json, r.ty, false)?
                };
                self.json_ctor(CtorKind::Parse, vec![arg], None, r, *unique, false, Format::default())
            }
            JsonExpr::Scalar(x) => {
                let mut arg = self.transform_expr(x)?;
                if expr_type(&arg) == UNKNOWNOID {
                    arg = self.coerce_type(arg, UNKNOWNOID, TEXTOID, -1, CoercionContext::Implicit, CoercionForm::ImplicitCast)?;
                }
                let r = Returning { ty: JSONOID, typmod: -1, format: Format::of(FormatType::Json) };
                self.json_ctor(CtorKind::Scalar, vec![arg], None, r, false, false, Format::default())
            }
            JsonExpr::Serialize { value, output } => {
                let arg = self.json_value("JSON_SERIALIZE()", value, FormatType::Json, 0, false)?;
                let mut r = self.json_output(output, true)?;
                if output.is_none() {
                    r = Returning { ty: TEXTOID, typmod: -1, format: Format::of(FormatType::Json) };
                } else if r.ty != BYTEAOID && !is_string(r.ty) {
                    return Err(PgError::new(code::DATATYPE_MISMATCH, format!("cannot use type {} in RETURNING clause of JSON_SERIALIZE()", format_type_be(r.ty))).with_hint("Try returning a string type or bytea."));
                }
                self.json_ctor(CtorKind::Serialize, vec![arg], None, r, false, false, Format::default())
            }
            JsonExpr::Is { expr, item, unique } => {
                let (arg, base) = self.json_parse_arg(expr, Format::default())?;
                if !matches!(base, TEXTOID | JSONOID | JSONBOID) {
                    return Err(errpos(PgError::new(code::DATATYPE_MISMATCH, format!("cannot use type {} in IS JSON predicate", format_type_be(expr_type(&arg)))), expr.location()));
                }
                node(JsonNode::Is { arg, item: *item, unique: *unique, base })
            }
            JsonExpr::Func(f) => {
                let f = self.json_func(f, loc)?;
                node(JsonNode::Func(f))
            }
        }
    }

    /// transformJsonAggConstructor(): the call of the aggregate that fits
    fn json_agg(&mut self, call: &Expr, jsonb: bool, absent: bool, unique: bool) -> PgResult<Node> {
        let mut call = call.clone();
        let f = match &mut call {
            Expr::Over { func, .. } => func,
            c => c,
        };
        if let Expr::Func { name, args, .. } = f {
            *name = format!(
                "pg_catalog.json{}_{}{}{}",
                if jsonb { "b" } else { "" },
                if args.len() == 2 { "object_agg" } else { "agg" },
                if unique { "_unique" } else { "" },
                if absent { "_strict" } else { "" }
            );
        }
        if let Expr::Over { func, .. } = &call
            && let Expr::Func { order_by, loc, .. } = &**func
            && !order_by.is_empty()
        {
            return Err(errpos(PgError::new(code::FEATURE_NOT_SUPPORTED, "aggregate ORDER BY is not implemented for window functions"), loc.get()));
        }
        self.transform_expr(&call)
    }

    /// transformJsonValueExpr()
    fn json_value(&mut self, construct: &str, v: &Value, default: FormatType, target: u32, isarg: bool) -> PgResult<Node> {
        let mut expr = self.transform_expr(&v.expr)?;
        let _ = construct;
        if expr_type(&expr) == UNKNOWNOID {
            expr = self.coerce_type(expr, UNKNOWNOID, TEXTOID, -1, CoercionContext::Implicit, CoercionForm::ImplicitCast)?;
        }
        let raw = expr.clone();
        let ty = expr_type(&expr);
        let loc = v.expr.location();
        let format = if v.format.ty != FormatType::Default {
            if v.format.encoding != Encoding::Default && ty != BYTEAOID {
                return Err(errpos(PgError::new(code::DATATYPE_MISMATCH, "JSON ENCODING clause is only allowed for bytea input type"), v.format.loc.get()));
            }
            if matches!(ty, JSONOID | JSONBOID) { FormatType::Default } else { v.format.ty }
        } else if isarg {
            // the types that jsonpath has
            if matches!(ty, BOOLOID | 1700 | 21 | 23 | 20 | 700 | 701 | 25 | 1043 | 1082 | 1083 | 1266 | 1114 | 1184) || is_string(ty) {
                return Ok(expr);
            }
            default
        } else if matches!(ty, JSONOID | JSONBOID) {
            FormatType::Default
        } else {
            default
        };
        if format == FormatType::Default && (target == 0 || ty == target) {
            return Ok(expr);
        }
        let only_cast = target != 0;
        if !isarg && !only_cast && ty != BYTEAOID && !is_string(ty) {
            let how = if v.format.ty == FormatType::Default { "implicit" } else { "explicit" };
            return Err(errpos(PgError::new(code::DATATYPE_MISMATCH, format!("cannot use non-string types with {how} FORMAT JSON clause")), v.format.loc.get().or(loc)));
        }
        let mut from = ty;
        if format == FormatType::Json && ty == BYTEAOID {
            expr = call(F_CONVERT_FROM, TEXTOID, vec![expr, encoding_const(v.format)]);
            from = TEXTOID;
        }
        let target = match (target, format) {
            (0, FormatType::Jsonb) => JSONBOID,
            (0, _) => JSONOID,
            (t, _) => t,
        };
        let coerced = match self.coerce_to_target_type(expr.clone(), from, target, -1, CoercionContext::Explicit, CoercionForm::ExplicitCast).map_err(|e| errpos(e, loc))? {
            Some(n) => n,
            None if only_cast => return Err(errpos(cannot_cast(from, target), loc)),
            None => call(if target == JSONOID { F_TO_JSON } else { F_TO_JSONB }, target, vec![expr.clone()]),
        };
        if coerced == expr {
            return Ok(raw);
        }
        Ok(Node::Json(Box::new(JsonNode::Value { raw, formatted: coerced, format: v.format })))
    }

    /// transformJsonOutput(); ty 0: nothing is said
    fn json_output(&mut self, o: &Option<Output>, allow_format: bool) -> PgResult<Returning> {
        let Some(o) = o else { return Ok(Returning { ty: 0, typmod: -1, format: Format::default() }) };
        let pseudo = || pg_err!(code::FEATURE_NOT_SUPPORTED, "returning pseudo-types is not supported in SQL/JSON functions");
        if matches!(o.ty.name.as_str(), "record" | "any" | "anyarray" | "anyelement" | "anynonarray" | "anyenum" | "anyrange" | "void" | "trigger" | "cstring" | "internal") {
            return pseudo();
        }
        let ty = o.ty.resolve().map_err(|e| errpos(e, o.ty.loc.get()))?;
        let mut r = Returning { ty: ty.oid(), typmod: crate::syscat::typmod_of(&ty), format: o.format };
        if crate::pgcat::type_row(r.ty).is_some_and(|t| t.typtype == 'p') {
            return pseudo();
        }
        if r.format.ty == FormatType::Default {
            r.format.ty = if r.ty == JSONBOID { FormatType::Jsonb } else { FormatType::Json };
            return Ok(r);
        }
        // checkJsonOutputFormat()
        let err = |m: &str| Err(errpos(PgError::new(code::FEATURE_NOT_SUPPORTED, m), r.format.loc.get()));
        if !allow_format && !matches!(r.ty, BYTEAOID | JSONOID | JSONBOID) && !is_string(r.ty) {
            return err("cannot use JSON format with non-string output types");
        }
        if r.format.ty == FormatType::Json {
            if r.ty != BYTEAOID && r.format.encoding != Encoding::Default {
                return err("cannot set JSON encoding for non-bytea output types");
            }
            if matches!(r.format.encoding, Encoding::Utf16 | Encoding::Utf32) {
                return err("unsupported JSON encoding").map_err(|e: PgError| e.with_hint("Only UTF8 JSON encoding is supported."));
            }
        }
        Ok(r)
    }

    /// transformJsonConstructorOutput()
    fn constructor_output(&mut self, o: &Option<Output>, args: &[Node]) -> PgResult<Returning> {
        let r = self.json_output(o, true)?;
        if r.ty != 0 {
            return Ok(r);
        }
        let jsonb = args.iter().any(|a| expr_type(a) == JSONBOID);
        Ok(Returning { ty: if jsonb { JSONBOID } else { JSONOID }, typmod: -1, format: Format::of(if jsonb { FormatType::Jsonb } else { FormatType::Json }) })
    }

    /// makeJsonConstructorExpr()
    #[allow(clippy::too_many_arguments)]
    fn json_ctor(&mut self, kind: CtorKind, args: Vec<Node>, func: Option<Node>, returning: Returning, unique: bool, absent: bool, format: Format) -> PgResult<Node> {
        let ty = match &func {
            Some(f) => expr_type(f),
            None if returning.format.ty == FormatType::Jsonb => JSONBOID,
            None => JSONOID,
        };
        let placeholder = Node::CaseTestExpr { ty, typmod: -1 };
        // coerceJsonFuncExpr()
        let coerced = if returning.ty == ty {
            placeholder.clone()
        } else if returning.format.ty == FormatType::Json && returning.ty == BYTEAOID {
            let text = self
                .coerce_to_target_type(placeholder.clone(), ty, TEXTOID, -1, CoercionContext::Assignment, CoercionForm::ImplicitCast)?
                .ok_or_else(|| cannot_cast(ty, TEXTOID))?;
            call(F_CONVERT_TO, BYTEAOID, vec![text, encoding_const(returning.format)])
        } else {
            self.coerce_to_target_type(placeholder.clone(), ty, returning.ty, returning.typmod, CoercionContext::Assignment, CoercionForm::ImplicitCast)?
                .ok_or_else(|| cannot_cast(ty, returning.ty))?
        };
        let coercion = (coerced != placeholder).then_some(coerced);
        Ok(Node::Json(Box::new(JsonNode::Ctor { kind, args, func, coercion, returning, unique, absent, format })))
    }

    /// transformJsonParseArg(): with the type that is looked at
    fn json_parse_arg(&mut self, e: &Expr, format: Format) -> PgResult<(Node, u32)> {
        let raw = self.transform_expr(e)?;
        let base = crate::pgtype::base_oid(expr_type(&raw));
        if base == BYTEAOID {
            let formatted = call(F_CONVERT_FROM, TEXTOID, vec![raw.clone(), encoding_const(format)]);
            return Ok((Node::Json(Box::new(JsonNode::Value { raw, formatted, format })), TEXTOID));
        }
        let (mut n, mut ty) = (raw, base);
        if base == UNKNOWNOID || is_string(base) {
            let from = expr_type(&n);
            n = match self.coerce_to_target_type(n, from, TEXTOID, -1, CoercionContext::Implicit, CoercionForm::ImplicitCast)? {
                Some(n) => n,
                None => return Err(errpos(cannot_cast(base, TEXTOID), e.location())),
            };
            ty = TEXTOID;
        }
        if format.encoding != Encoding::Default {
            return Err(errpos(PgError::new(code::FEATURE_NOT_SUPPORTED, "cannot use JSON FORMAT ENCODING clause for non-bytea input types"), format.loc.get()));
        }
        Ok((n, ty))
    }

    /// The values of PASSING (transformJsonPassingArgs())
    fn json_passing(&mut self, name: &str, passing: &[(String, Value)]) -> PgResult<Vec<(String, Node)>> {
        passing.iter().map(|(n, v)| Ok((n.clone(), self.json_value(name, v, FormatType::Jsonb, 0, true)?))).collect()
    }

    /// transformJsonFuncExpr()
    fn json_func(&mut self, f: &Func, loc: Loc) -> PgResult<FuncNode> {
        use BehaviorType as B;
        let name = f.op.name();
        if let Some(o) = &f.output
            && f.op != FuncOp::Query
            && f.format_said(o)
        {
            return Err(errpos(PgError::new(code::SYNTAX_ERROR, format!("cannot specify FORMAT JSON in RETURNING clause of {name}()")), o.format.loc.get()));
        }
        let check = |b: &Option<Behavior>, on: &str, allowed: &[B], list: &str, column: &str| -> PgResult<()> {
            match b {
                Some(b) if !allowed.contains(&b.ty) => {
                    let (m, whose) = match &f.column {
                        None => (format!("invalid {on} behavior"), format!("{name}()")),
                        Some(c) => (format!("invalid {on} behavior for column \"{c}\""), column.to_string()),
                    };
                    Err(errpos(PgError::new(code::SYNTAX_ERROR, m).with_detail(format!("Only {list} is allowed in {on} for {whose}.")), b.loc.get()))
                }
                _ => Ok(()),
            }
        };
        match f.op {
            FuncOp::Query => {
                if f.quotes == Quotes::Omit && matches!(f.wrapper, Wrapper::Conditional | Wrapper::Unconditional) {
                    return Err(errpos(PgError::new(code::SYNTAX_ERROR, "SQL/JSON QUOTES behavior must not be specified when WITH WRAPPER is used"), loc.get()));
                }
                let allowed = [B::Error, B::Null, B::Empty, B::EmptyArray, B::EmptyObject, B::Default];
                for (b, on) in [(&f.on_empty, "ON EMPTY"), (&f.on_error, "ON ERROR")] {
                    check(b, on, &allowed, "ERROR, NULL, EMPTY ARRAY, EMPTY OBJECT, or DEFAULT expression", "formatted columns")?;
                }
            }
            FuncOp::Exists => check(&f.on_error, "ON ERROR", &[B::Error, B::True, B::False, B::Unknown], "ERROR, TRUE, FALSE, or UNKNOWN", "EXISTS columns")?,
            FuncOp::Value => {
                for (b, on) in [(&f.on_empty, "ON EMPTY"), (&f.on_error, "ON ERROR")] {
                    check(b, on, &[B::Error, B::Null, B::Default], "ERROR, NULL, or DEFAULT expression", "scalar columns")?;
                }
            }
        }
        let item = match &f.item {
            Some(v) => Some(self.json_value(name, v, if f.op == FuncOp::Query { FormatType::Jsonb } else { FormatType::Default }, JSONBOID, false)?),
            None => None,
        };
        let path = self.transform_expr(&f.path)?;
        let from = expr_type(&path);
        let path = match self.coerce_to_target_type(path, from, JSONPATHOID, -1, CoercionContext::Explicit, CoercionForm::ImplicitCast).map_err(|e| errpos(e, f.path.location()))? {
            Some(p) => p,
            None => return Err(errpos(PgError::new(code::DATATYPE_MISMATCH, format!("JSON path expression must be of type jsonpath, not of type {}", format_type_be(from))), f.path.location())),
        };
        let passing = self.json_passing(name, &f.passing)?;
        let mut r = self.json_output(&f.output, false)?;
        let (mut use_json, mut use_io) = (false, false);
        let mut omit_quotes = false;
        let default = match f.op {
            FuncOp::Exists => {
                if r.ty == 0 {
                    r.ty = BOOLOID;
                }
                use_json = r.ty != BOOLOID;
                B::False
            }
            FuncOp::Query => {
                if r.ty == 0 {
                    r.ty = JSONBOID;
                }
                omit_quotes = f.quotes == Quotes::Omit;
                use_json = r.ty != JSONBOID || omit_quotes;
                B::Null
            }
            FuncOp::Value => {
                if r.ty == 0 {
                    r.ty = TEXTOID;
                }
                r.format = Format::default();
                omit_quotes = true;
                if r.ty != TEXTOID {
                    if crate::pgtype::domain_has_constraints(r.ty) { use_json = true } else { use_io = true }
                }
                B::Null
            }
        };
        let on_empty = if f.op == FuncOp::Exists { None } else { Some(self.json_behavior(&f.on_empty, default, &r)?) };
        let on_error = self.json_behavior(&f.on_error, default, &r)?;
        Ok(FuncNode {
            op: f.op,
            item,
            format: f.item.as_ref().map_or(f.output.as_ref().map(|o| o.format).unwrap_or_default(), |i| i.format),
            path,
            passing,
            returning: r,
            wrapper: f.wrapper,
            omit_quotes,
            on_empty,
            on_error,
            use_json,
            use_io,
            column: f.column.clone(),
        })
    }

    /// transformJsonBehavior()
    fn json_behavior(&mut self, b: &Option<Behavior>, default: BehaviorType, r: &Returning) -> PgResult<BehaviorNode> {
        use BehaviorType as B;
        let ty = b.as_ref().map_or(default, |b| b.ty);
        let mut at = b.as_ref().and_then(|b| b.loc.get());
        let given = b.as_ref().and_then(|b| b.expr.as_ref());
        let konst = |ty: u32, value: Datum| Some(Node::Const { ty, typmod: -1, value });
        let json = |s: &str| konst(JSONBOID, crate::adt::json::jsonb_in(s).map_or(Datum::Null, crate::adt::json::datum));
        let expr = match (ty, given) {
            (B::Default, Some(e)) => {
                at = e.location();
                let bad = |m: &str| Err(errpos(PgError::new(code::DATATYPE_MISMATCH, m), at));
                let srfs = self.ps.last_srf().0;
                let n = self.transform_expr(e)?;
                if !valid_default(&n) {
                    return bad("can only specify a constant, non-aggregate function, or operator expression for DEFAULT");
                }
                let mut vars = false;
                n.clone().map(&mut |x| {
                    vars |= matches!(x, Node::Var { .. });
                    if let Node::Bound { expr, .. } = x {
                        vars |= !matches!(expr, crate::plan::BExpr::Const(_));
                    }
                    None
                });
                if vars {
                    return bad("DEFAULT expression must not contain column references");
                }
                if self.ps.last_srf().0 != srfs || super::returns_set(&n) {
                    return bad("DEFAULT expression must not return a set");
                }
                if let Node::CollateExpr { collation, .. } = &n
                    && collation != "default"
                    && super::type_is_collatable(r.ty)
                {
                    return Err(errpos(
                        PgError::new("42P21", "collation of DEFAULT expression conflicts with RETURNING clause").with_detail(format!("\"{collation}\" versus \"default\"")),
                        at,
                    ));
                }
                Some(n)
            }
            // GetJsonBehaviorConst()
            (B::EmptyArray, _) => json("[]"),
            (B::EmptyObject, _) => json("{}"),
            (B::True | B::False, _) => konst(BOOLOID, Datum::Bool(ty == B::True)),
            (B::Error, _) => None,
            _ => konst(INT4OID, Datum::Null),
        };
        let mut coerce = false;
        let expr = match expr {
            Some(e) if expr_type(&e) != r.ty || (r.typmod >= 0 && !null_const(&e)) => {
                let from = expr_type(&e);
                if null_const(&e) || from == JSONBOID || (from == BOOLOID && crate::pgtype::base_oid(r.ty) != INT4OID) {
                    coerce = true;
                    if from == BOOLOID { json(if ty == B::True { "true" } else { "false" }) } else { Some(e) }
                } else {
                    let how = if matches!(type_category(r.ty), 'S' | 'V') { CoercionContext::Assignment } else { CoercionContext::Explicit };
                    match self.coerce_to_target_type(e, from, r.ty, r.typmod, how, CoercionForm::ExplicitCast).map_err(|e| errpos(e, at))? {
                        Some(n) => Some(n),
                        None => {
                            let e = PgError::new(code::CANNOT_COERCE, format!("cannot cast behavior expression of type {} to {}", format_type_be(from), format_type_be(r.ty)));
                            let e = if ty == B::Default { e.with_hint(format!("You will need to explicitly cast the expression to type {}.", format_type_be(r.ty))) } else { e };
                            return Err(errpos(e, at));
                        }
                    }
                }
            }
            e => e,
        };
        Ok(BehaviorNode { ty, expr, coerce })
    }

    /// transformJsonTable()
    pub fn transform_json_table(&mut self, t: &JsonTable) -> PgResult<TableNode> {
        if let Some(b) = &t.on_error
            && !matches!(b.ty, BehaviorType::Error | BehaviorType::Empty | BehaviorType::EmptyArray)
        {
            return Err(errpos(
                PgError::new(code::SYNTAX_ERROR, "invalid ON ERROR behavior").with_detail("Only EMPTY [ ARRAY ] or ERROR is allowed in the top-level ON ERROR clause."),
                b.loc.get(),
            ));
        }
        let mut names = Vec::new();
        let mut generated = 0;
        let root = t.path_name.clone().unwrap_or_else(|| path_name(&mut generated));
        names.push(root.clone());
        check_duplicates(&t.columns, &mut names)?;
        let item = self.json_value("JSON_TABLE", &t.item, FormatType::Jsonb, JSONBOID, false)?;
        let path = self.json_table_path(&t.path)?;
        let passing = self.json_passing("JSON_TABLE", &t.passing)?;
        let mut cols = Vec::new();
        let plan = self.json_table_columns(t, &t.columns, path, root, &mut generated, &mut cols)?;
        Ok(TableNode { item, passing, on_error: t.on_error.as_ref().map_or(BehaviorType::EmptyArray, |b| b.ty), cols, plan })
    }

    fn json_table_path(&mut self, p: &(String, Loc)) -> PgResult<Arc<crate::adt::jsonpath::JsonPath>> {
        match self.ps.input_literal(&p.0, &DataType::JsonPath).map_err(|e| errpos(e, p.1.get()))? {
            Datum::JsonPath(p) => Ok(p),
            _ => pg_err!(code::INTERNAL_ERROR, "jsonpath expected"),
        }
    }

    /// transformJsonTableColumns()
    fn json_table_columns(
        &mut self,
        t: &JsonTable,
        columns: &[Column],
        path: Arc<crate::adt::jsonpath::JsonPath>,
        name: String,
        generated: &mut usize,
        out: &mut Vec<(String, DataType, Option<Node>)>,
    ) -> PgResult<TablePlan> {
        let first = out.len();
        let mut ordinality = false;
        for c in columns {
            if c.kind == ColumnKind::Nested {
                continue;
            }
            if c.kind == ColumnKind::Ordinality {
                if ordinality {
                    return Err(errpos(PgError::new(code::SYNTAX_ERROR, "only one FOR ORDINALITY column is allowed"), c.loc.get()));
                }
                ordinality = true;
                out.push((c.name.clone(), DataType::Int4, None));
                continue;
            }
            let ty = c.ty.as_ref().expect("the type of a column");
            let dt = ty.resolve().map_err(|e| errpos(e, ty.loc.get()))?;
            // isCompositeType()
            let composite = matches!(crate::pgtype::base_type(&dt), DataType::Json | DataType::Jsonb | DataType::Record | DataType::Array(_) | DataType::Composite(_));
            let op = match c.kind {
                ColumnKind::Exists => FuncOp::Exists,
                ColumnKind::Regular if !composite && c.quotes == Quotes::Unspec && c.wrapper == Wrapper::Unspec => FuncOp::Value,
                _ => FuncOp::Query,
            };
            let text = match &c.path {
                Some(p) => Expr::Literal(Literal::String(p.0.clone()), p.1),
                None => {
                    let mut s = String::from("$.");
                    crate::adt::json::escape_json(&mut s, &c.name);
                    Expr::Literal(Literal::String(s), Loc::NONE)
                }
            };
            let f = Func {
                op,
                item: None,
                path: text,
                passing: t.passing.clone(),
                output: Some(Output { ty: ty.clone(), format: c.format }),
                wrapper: c.wrapper,
                quotes: c.quotes,
                on_empty: c.on_empty.clone(),
                on_error: c.on_error.clone(),
                column: Some(c.name.clone()),
            };
            let f = self.json_func(&f, c.loc).map_err(|e| errpos(e, c.loc.get()))?;
            out.push((c.name.clone(), dt, Some(Node::Json(Box::new(JsonNode::Func(f))))));
        }
        let cols = (first, out.len());
        // transformJsonTableNestedColumns()
        let mut child: Option<Box<TablePlan>> = None;
        for c in columns.iter().filter(|c| c.kind == ColumnKind::Nested) {
            let name = c.path_name.as_ref().map_or_else(|| path_name(generated), |n| n.0.clone());
            let path = self.json_table_path(c.path.as_ref().expect("the path of nested columns"))?;
            let nested = Box::new(self.json_table_columns(t, &c.columns, path, name, generated, out)?);
            child = Some(match child {
                Some(p) => Box::new(TablePlan::Join(p, nested)),
                None => nested,
            });
        }
        Ok(TablePlan::Scan { path, name, cols, child })
    }
}

impl Func {
    fn format_said(&self, o: &Output) -> bool {
        o.format.ty != FormatType::Default || o.format.encoding != Encoding::Default
    }
}

/// generateJsonTablePathName()
fn path_name(n: &mut usize) -> String {
    *n += 1;
    format!("json_table_path_{}", *n - 1)
}

/// CheckDuplicateColumnOrPathNames()
fn check_duplicates(columns: &[Column], names: &mut Vec<String>) -> PgResult<()> {
    for c in columns {
        let name = match (&c.path_name, c.kind) {
            (Some((n, at)), ColumnKind::Nested) => Some((n, *at)),
            (None, ColumnKind::Nested) => None,
            _ => Some((&c.name, c.loc)),
        };
        if let Some((name, loc)) = name {
            if names.contains(name) {
                return Err(errpos(PgError::new("42712", format!("duplicate JSON_TABLE column or path name: {name}")), loc.get()));
            }
            names.push(name.clone());
        }
        check_duplicates(&c.columns, names)?;
    }
    Ok(())
}
