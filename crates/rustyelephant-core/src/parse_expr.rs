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
//! what pg_get_expr() deparses; the binder (analyze.rs) still builds the
//! executable plan nodes separately.
//!
//! Only the expression forms a column default can contain are handled:
//! anything else (column references, subqueries, aggregates) returns an
//! error, which pg_get_expr's callers treat as "not transformable".

use crate::ast::{self, Expr, Literal};
use crate::error::{PgError, PgResult, code};
use crate::nodes::*;
use crate::pg_err;
use crate::pgcat::parse_coerce::{CoercionContext, CoercionPath, can_coerce_type, find_coercion_pathway};
use crate::pgcat::{self, BOOLOID, TEXTOID, UNKNOWNOID};
use crate::types::{DataType, Datum};

const INT4OID: u32 = 23;

fn unsupported(what: &str) -> PgError {
    PgError::new(code::FEATURE_NOT_SUPPORTED, format!("{what} cannot be transformed yet"))
}

/// cookDefault(): transform a column default and coerce it to the
/// column's type (assignment coercion, shown as an implicit cast)
pub fn cook_default(e: &Expr, col: &DataType) -> PgResult<Node> {
    let n = transform_expr(e)?;
    let ty = expr_type(&n);
    let target = col.oid();
    let typmod = crate::syscat::typmod_of(col);
    match coerce_to_target_type(n, ty, target, typmod, CoercionContext::Assignment, CoercionForm::ImplicitCast)? {
        Some(n) => Ok(n),
        None => pg_err!(
            code::DATATYPE_MISMATCH,
            "column is of type {} but default expression is of type {}",
            pgcat::format_type_be(target),
            pgcat::format_type_be(ty)
        ),
    }
}

/// transformExprRecurse()
pub fn transform_expr(e: &Expr) -> PgResult<Node> {
    match e {
        Expr::Literal(l, _) => Ok(make_const(l)),
        Expr::Cast { expr, type_name, .. } => transform_type_cast(expr, type_name),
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
                    args.push(coerce_to_boolean(transform_expr(x)?, ctx)?);
                }
                Ok(Node::BoolExpr { op: bop, args })
            }
            _ => {
                let l = transform_expr(left)?;
                let r = transform_expr(right)?;
                make_op(op, Some(l), r)
            }
        },
        Expr::UnaryOp { op, expr, .. } if op == "not" => {
            Ok(Node::BoolExpr { op: BoolOp::Not, args: vec![coerce_to_boolean(transform_expr(expr)?, "NOT")?] })
        }
        Expr::UnaryOp { op, expr, .. } => make_op(op, None, transform_expr(expr)?),
        Expr::IsNull { expr, negated, .. } => Ok(Node::NullTest { arg: Box::new(transform_expr(expr)?), is_null: !negated }),
        Expr::IsBool { expr, value, negated, .. } => {
            let (kind, ctx) = match (value, negated) {
                (Some(true), false) => (BoolTestType::IsTrue, "IS TRUE"),
                (Some(true), true) => (BoolTestType::IsNotTrue, "IS NOT TRUE"),
                (Some(false), false) => (BoolTestType::IsFalse, "IS FALSE"),
                (Some(false), true) => (BoolTestType::IsNotFalse, "IS NOT FALSE"),
                (None, false) => (BoolTestType::IsUnknown, "IS UNKNOWN"),
                (None, true) => (BoolTestType::IsNotUnknown, "IS NOT UNKNOWN"),
            };
            Ok(Node::BooleanTest { arg: Box::new(coerce_to_boolean(transform_expr(expr)?, ctx)?), kind })
        }
        Expr::IsDistinctFrom { left, right, negated, .. } => {
            // transformAExprDistinct(): an = operator relabeled
            let Node::OpExpr { opno, ret, args } = make_op("=", Some(transform_expr(left)?), transform_expr(right)?)? else {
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
            let pair = |lo: &Expr, hi: &Expr| -> PgResult<Node> {
                let a1 = make_op(o1, Some(transform_expr(expr)?), transform_expr(lo)?)?;
                let a2 = make_op(o2, Some(transform_expr(expr)?), transform_expr(hi)?)?;
                Ok(Node::BoolExpr { op: bop, args: vec![coerce_to_boolean(a1, ctx)?, coerce_to_boolean(a2, ctx)?] })
            };
            let first = pair(low, high)?;
            if !*symmetric {
                return Ok(first);
            }
            let second = pair(high, low)?;
            let outer = if *negated { BoolOp::And } else { BoolOp::Or };
            Ok(Node::BoolExpr { op: outer, args: vec![first, second] })
        }
        Expr::InList { expr, list, negated, .. } => transform_in(expr, list, *negated),
        // transformAExprOpAny() / transformAExprOpAll(): make_scalar_array_op()
        Expr::AnyAll { op, left, right, all, .. } => make_scalar_array_op(op, !*all, transform_expr(left)?, transform_expr(right)?),
        Expr::Like { expr, pattern, case_insensitive, negated, .. } => {
            let op = match (case_insensitive, negated) {
                (false, false) => "~~",
                (false, true) => "!~~",
                (true, false) => "~~*",
                (true, true) => "!~~*",
            };
            make_op(op, Some(transform_expr(expr)?), transform_expr(pattern)?)
        }
        Expr::Case { operand, whens, else_expr, .. } => transform_case(operand.as_deref(), whens, else_expr.as_deref()),
        Expr::Func { name, args, star, distinct, filter, order_by, sql_syntax, .. } => {
            if *star || *distinct || filter.is_some() || !order_by.is_empty() {
                return Err(unsupported("aggregate call"));
            }
            transform_func(name, args, *sql_syntax)
        }
        Expr::Array(items, _) => transform_array(items, 0, 0, -1),
        Expr::Collate { expr, collation, .. } => {
            let arg = transform_expr(expr)?;
            Ok(Node::CollateExpr { arg: Box::new(arg), collation: collation.clone() })
        }
        _ => Err(unsupported("this expression")),
    }
}

/// make_const()
fn make_const(l: &Literal) -> Node {
    let (d, ty) = crate::analyze::literal_datum(l);
    let oid = if ty == DataType::Unknown { UNKNOWNOID } else { ty.oid() };
    Node::Const { ty: oid, typmod: -1, value: d }
}

/// transformTypeCast()
fn transform_type_cast(arg: &Expr, tn: &ast::TypeName) -> PgResult<Node> {
    let target = tn.resolve()?;
    let (toid, tmod) = (target.oid(), crate::syscat::typmod_of(&target));
    let expr = match (arg, target.elem_type()) {
        (Expr::Array(items, _), Some(elem)) => transform_array(items, toid, elem.oid(), tmod)?,
        _ => transform_expr(arg)?,
    };
    let input = expr_type(&expr);
    match coerce_to_target_type(expr, input, toid, tmod, CoercionContext::Explicit, CoercionForm::ExplicitCast)? {
        Some(n) => Ok(n),
        None => pg_err!(code::CANNOT_COERCE, "cannot cast type {} to {}", pgcat::format_type_be(input), pgcat::format_type_be(toid)),
    }
}

/// transformArrayExpr(); array_ty 0: from the elements
fn transform_array(items: &[Expr], array_ty: u32, elem_ty: u32, typmod: i32) -> PgResult<Node> {
    let mut multidims = false;
    let mut elems = Vec::new();
    for e in items {
        if let Expr::Array(sub, _) = e {
            elems.push(transform_array(sub, array_ty, elem_ty, typmod)?);
            multidims = true;
        } else {
            let n = transform_expr(e)?;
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
        let common = select_common_type(&elems, "ARRAY")?;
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
            match coerce_to_target_type(e, t, coerce_to, typmod, CoercionContext::Explicit, CoercionForm::ExplicitCast)? {
                Some(n) => n,
                None => return pg_err!(code::CANNOT_COERCE, "cannot cast type {} to {}", pgcat::format_type_be(t), pgcat::format_type_be(coerce_to)),
            }
        } else {
            coerce_to_common_type(e, coerce_to, "ARRAY")?
        });
    }
    Ok(Node::ArrayExpr { array_ty, elem_ty, elements: out, multidims })
}

/// select_common_type() over nodes
fn select_common_type(nodes: &[Node], context: &str) -> PgResult<u32> {
    let types: Vec<u32> = nodes.iter().map(expr_type).collect();
    pgcat::parse_coerce::select_common_type_from_oids(&types).map_err(|(a, b)| {
        PgError::new(code::DATATYPE_MISMATCH, format!("{context} types {} and {} cannot be matched", pgcat::format_type_be(a), pgcat::format_type_be(b)))
    })
}

/// coerce_to_common_type()
fn coerce_to_common_type(n: Node, target: u32, context: &str) -> PgResult<Node> {
    let input = expr_type(&n);
    if input == target {
        return Ok(n);
    }
    if can_coerce_type(input, target, CoercionContext::Implicit) {
        coerce_type(n, input, target, -1, CoercionContext::Implicit, CoercionForm::ImplicitCast)
    } else {
        pg_err!(code::CANNOT_COERCE, "{context} could not convert type {} to {}", pgcat::format_type_be(input), pgcat::format_type_be(target))
    }
}

/// coerce_to_boolean()
fn coerce_to_boolean(n: Node, context: &str) -> PgResult<Node> {
    let input = expr_type(&n);
    if input == BOOLOID {
        return Ok(n);
    }
    match coerce_to_target_type(n, input, BOOLOID, -1, CoercionContext::Assignment, CoercionForm::ImplicitCast)? {
        Some(n) => Ok(n),
        None => pg_err!(code::DATATYPE_MISMATCH, "argument of {context} must be type boolean, not type {}", pgcat::format_type_be(input)),
    }
}

/// coerce_to_target_type(): None when no coercion exists
pub fn coerce_to_target_type(n: Node, exprtype: u32, target: u32, typmod: i32, ccontext: CoercionContext, cformat: CoercionForm) -> PgResult<Option<Node>> {
    if !can_coerce_type(exprtype, target, ccontext) {
        return Ok(None);
    }
    // a COLLATE clause stays outermost
    if let Node::CollateExpr { arg, collation } = n {
        let inner = coerce_to_target_type(*arg, exprtype, target, typmod, ccontext, cformat)?;
        return Ok(inner.map(|i| if type_is_collatable(target) { Node::CollateExpr { arg: Box::new(i), collation } } else { i }));
    }
    let before = n.clone();
    let r = coerce_type(n, exprtype, target, typmod, ccontext, cformat)?;
    let hide = r != before && !matches!(r, Node::Const { .. });
    Ok(Some(coerce_type_typmod(r, target, typmod, ccontext, cformat, hide)?))
}

fn type_is_collatable(t: u32) -> bool {
    pgcat::type_row(t).is_some_and(|r| r.collation != 0)
}

/// coerce_type()
pub fn coerce_type(n: Node, input: u32, target: u32, typmod: i32, ccontext: CoercionContext, cformat: CoercionForm) -> PgResult<Node> {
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
    if input == UNKNOWNOID {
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
                    crate::types::datum_from_text(&s, &ty)?
                }
            };
            return Ok(Node::Const { ty: target, typmod: inmod, value: v });
        }
    }
    if let Node::CollateExpr { arg, collation } = n {
        let r = coerce_type(*arg, input, target, typmod, ccontext, cformat)?;
        return Ok(if type_is_collatable(target) { Node::CollateExpr { arg: Box::new(r), collation } } else { r });
    }
    match find_coercion_pathway(target, input, ccontext) {
        CoercionPath::None => {
            if target == RECORDOID || target == RECORDARRAYOID {
                return Ok(n);
            }
            pg_err!(code::INTERNAL_ERROR, "failed to find conversion function from {} to {}", format_type_be(input), format_type_be(target))
        }
        CoercionPath::RelabelType => Ok(Node::RelabelType { arg: Box::new(n), ty: target, typmod: -1, format: cformat }),
        path => build_coercion_expression(n, path, target, typmod, ccontext, cformat),
    }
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

/// coerce_type_typmod()
fn coerce_type_typmod(n: Node, target: u32, typmod: i32, ccontext: CoercionContext, cformat: CoercionForm, hide: bool) -> PgResult<Node> {
    if typmod == expr_typmod(&n) {
        return Ok(n);
    }
    let n = if hide { hide_coercion_node(n) } else { n };
    let path = if typmod < 0 { CoercionPath::None } else { find_typmod_coercion_function(target) };
    if path != CoercionPath::None {
        build_coercion_expression(n, path, target, typmod, ccontext, cformat)
    } else {
        Ok(apply_relabel_type(n, target, typmod, cformat))
    }
}

/// hide_coercion_node()
fn hide_coercion_node(n: Node) -> Node {
    match n {
        Node::FuncExpr { funcid, ret, variadic, args, .. } => Node::FuncExpr { funcid, ret, variadic, format: CoercionForm::ImplicitCast, args },
        Node::RelabelType { arg, ty, typmod, .. } => Node::RelabelType { arg, ty, typmod, format: CoercionForm::ImplicitCast },
        Node::CoerceViaIO { arg, ty, .. } => Node::CoerceViaIO { arg, ty, format: CoercionForm::ImplicitCast },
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

/// build_coercion_expression()
fn build_coercion_expression(n: Node, path: CoercionPath, target: u32, typmod: i32, ccontext: CoercionContext, cformat: CoercionForm) -> PgResult<Node> {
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
            let Some(elem) = coerce_to_target_type(ctest, elem_src, elem_target, typmod, ccontext, cformat)? else {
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
fn make_fn_arguments(args: Vec<Node>, actual: &[u32], declared: &[u32]) -> PgResult<Vec<Node>> {
    let mut out = Vec::new();
    for (i, a) in args.into_iter().enumerate() {
        let (from, to) = (actual[i], declared.get(i).copied().unwrap_or(actual[i]));
        out.push(if from != to { coerce_type(a, from, to, -1, CoercionContext::Implicit, CoercionForm::ImplicitCast)? } else { a });
    }
    Ok(out)
}

/// make_op()
fn make_op(opname: &str, l: Option<Node>, r: Node) -> PgResult<Node> {
    let name = opname.strip_prefix("pg_catalog.").map(|n| format!("pg_catalog.{n}")).unwrap_or_else(|| opname.to_string());
    let rt = expr_type(&r);
    let (op, args, actual) = match l {
        Some(l) => {
            let lt = expr_type(&l);
            (pgcat::parse_oper::oper(&name, lt, rt)?, vec![l, r], vec![lt, rt])
        }
        None => (pgcat::parse_oper::left_oper(&name, rt)?, vec![r], vec![rt]),
    };
    if op.code == 0 {
        return pg_err!(code::UNDEFINED_FUNCTION, "operator is only a shell: {}", op.name);
    }
    let mut declared = if actual.len() == 2 { vec![op.left, op.right] } else { vec![op.right] };
    let ret = pgcat::parse_coerce::enforce_generic_type_consistency(&actual, &mut declared, op.result, false)?;
    for (d, a) in declared.iter_mut().zip(actual.iter()) {
        if pgcat::parse_coerce::is_polymorphic_type(*d) {
            *d = *a;
        }
    }
    let args = make_fn_arguments(args, &actual, &declared)?;
    Ok(Node::OpExpr { opno: op.oid, ret, args })
}

/// make_scalar_array_op()
fn make_scalar_array_op(opname: &str, use_or: bool, l: Node, r: Node) -> PgResult<Node> {
    let lt = expr_type(&l);
    let at = expr_type(&r);
    let rt = pgcat::get_element_type(at);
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
    let args = make_fn_arguments(vec![l, r], &[lt, at], &[declared[0], arr_decl])?;
    Ok(Node::ScalarArrayOpExpr { opno: op.oid, use_or, args })
}

/// transformAExprIn()
fn transform_in(expr: &Expr, list: &[Expr], negated: bool) -> PgResult<Node> {
    let (opname, use_or) = if negated { ("<>", false) } else { ("=", true) };
    let lexpr = transform_expr(expr)?;
    let mut rexprs = Vec::new();
    for x in list {
        rexprs.push(transform_expr(x)?);
    }
    let mut result: Option<Node> = None;
    // column defaults have no Vars, so every element is a non-Var
    if rexprs.len() > 1 {
        let mut all = vec![lexpr.clone()];
        all.extend(rexprs.iter().cloned());
        if let Ok(scalar) = select_common_type(&all, "IN") {
            let ok = all.iter().all(|n| can_coerce_type(expr_type(n), scalar, CoercionContext::Implicit));
            let array_ty = if ok && scalar != pgcat::RECORDOID { pgcat::get_array_type(scalar) } else { 0 };
            if array_ty != 0 {
                let mut elems = Vec::new();
                for r in rexprs.drain(..) {
                    elems.push(coerce_to_common_type(r, scalar, "IN")?);
                }
                let a = Node::ArrayExpr { array_ty, elem_ty: scalar, elements: elems, multidims: false };
                result = Some(make_scalar_array_op(opname, use_or, lexpr.clone(), a)?);
            }
        }
    }
    for r in rexprs {
        let cmp = coerce_to_boolean(make_op(opname, Some(lexpr.clone()), r)?, "IN")?;
        result = Some(match result {
            None => cmp,
            Some(prev) => Node::BoolExpr { op: if use_or { BoolOp::Or } else { BoolOp::And }, args: vec![prev, cmp] },
        });
    }
    result.ok_or_else(|| unsupported("an empty IN list"))
}

/// transformCaseExpr()
fn transform_case(operand: Option<&Expr>, whens: &[(Expr, Expr)], else_expr: Option<&Expr>) -> PgResult<Node> {
    let arg = match operand {
        Some(o) => {
            let a = transform_expr(o)?;
            let t = expr_type(&a);
            Some(if t == UNKNOWNOID { coerce_type(a, UNKNOWNOID, TEXTOID, -1, CoercionContext::Implicit, CoercionForm::ImplicitCast)? } else { a })
        }
        None => None,
    };
    let placeholder = arg.as_ref().map(|a| Node::CaseTestExpr { ty: expr_type(a), typmod: expr_typmod(a) });
    let mut conds = Vec::new();
    let mut results = Vec::new();
    for (w, r) in whens {
        let c = transform_expr(w)?;
        let c = match &placeholder {
            Some(p) => make_op("=", Some(p.clone()), c)?,
            None => c,
        };
        conds.push(coerce_to_boolean(c, "CASE/WHEN")?);
        results.push(transform_expr(r)?);
    }
    let defresult = match else_expr {
        Some(e) => transform_expr(e)?,
        None => Node::Const { ty: UNKNOWNOID, typmod: -1, value: Datum::Null },
    };
    // the default result comes first in the type resolution
    let mut all = vec![defresult.clone()];
    all.extend(results.iter().cloned());
    let ptype = select_common_type(&all, "CASE")?;
    let defresult = coerce_to_common_type(defresult, ptype, "CASE/ELSE")?;
    let mut out = Vec::new();
    for (c, r) in conds.into_iter().zip(results) {
        out.push((c, coerce_to_common_type(r, ptype, "CASE/WHEN")?));
    }
    Ok(Node::CaseExpr { ty: ptype, arg: arg.map(Box::new), whens: out, defresult: Box::new(defresult) })
}

/// FuncCall: the grammar constructs that are not pg_proc calls, then
/// ParseFuncOrColumn()
fn transform_func(qualified: &str, args: &[Expr], sql_syntax: bool) -> PgResult<Node> {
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
    if qualified == name {
        match name {
            "coalesce" | "greatest" | "least" => {
                let mut nodes = Vec::new();
                for a in args {
                    nodes.push(transform_expr(a)?);
                }
                let ctx = name.to_uppercase();
                let ty = select_common_type(&nodes, &ctx)?;
                let mut out = Vec::new();
                for n in nodes {
                    out.push(coerce_to_common_type(n, ty, &ctx)?);
                }
                return Ok(match name {
                    "coalesce" => Node::CoalesceExpr { ty, args: out },
                    "greatest" => Node::MinMaxExpr { ty, op: MinMaxOp::Greatest, args: out },
                    _ => Node::MinMaxExpr { ty, op: MinMaxOp::Least, args: out },
                });
            }
            "nullif" if args.len() == 2 => {
                let Node::OpExpr { opno, ret, args } = make_op("=", Some(transform_expr(&args[0])?), transform_expr(&args[1])?)? else {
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
    parse_func_or_column(qualified, args, sql_syntax)
}

/// ParseFuncOrColumn() for plain function calls
fn parse_func_or_column(qualified: &str, args: &[Expr], sql_syntax: bool) -> PgResult<Node> {
    use pgcat::parse_func::{FuncDetail, func_get_detail, func_lookup_error};
    let func_variadic = matches!(args.last(), Some(Expr::Variadic(_)));
    let mut fargs = Vec::new();
    for a in args {
        let a = if let Expr::Variadic(x) = a { &**x } else { a };
        fargs.push(transform_expr(a)?);
    }
    let actual: Vec<u32> = fargs.iter().map(expr_type).collect();
    let unknown_const = fargs.len() == 1 && matches!(fargs[0], Node::Const { ty: UNKNOWNOID, .. });
    let m = match func_get_detail(qualified, &actual, unknown_const, !func_variadic, true)? {
        FuncDetail::Coercion { target } => {
            let a = fargs.pop().unwrap();
            return coerce_type(a, actual[0], target, -1, CoercionContext::Explicit, CoercionForm::ExplicitCall);
        }
        FuncDetail::Found(m) => m,
        d => return Err(func_lookup_error(qualified, &actual, &d)),
    };
    if m.proc.kind != 'f' {
        return Err(unsupported("aggregate or window function call"));
    }
    if m.proc.retset {
        return Err(unsupported("set-returning function call"));
    }
    let mut declared = m.true_typeids.clone();
    let ret = pgcat::parse_coerce::enforce_generic_type_consistency(&actual, &mut declared, m.proc.ret, true)?;
    for (d, a) in declared.iter_mut().zip(actual.iter()) {
        if pgcat::parse_coerce::is_polymorphic_type(*d) {
            *d = *a;
        }
    }
    let mut fargs = make_fn_arguments(fargs, &actual, &declared)?;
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
