//! The expression nodes of src/include/nodes/primnodes.h (PostgreSQL 19.0)
//! that parse analysis produces for expressions rustyelephant stores and
//! deparses, plus nodeFuncs.c's exprType() and exprTypmod().
//!
//! parse_expr.rs builds these trees the way transformExpr() does,
//! ruleutils.rs prints them back, and the binder (analyze.rs) turns them
//! into the executor's plan expressions (plan.rs), as ExecInitExpr() does.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::pgcat;
use crate::types::{DataType, Datum};

/// CoercionForm
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoercionForm {
    ExplicitCall,
    ExplicitCast,
    ImplicitCast,
    SqlSyntax,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoolOp {
    And,
    Or,
    Not,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoolTestType {
    IsTrue,
    IsNotTrue,
    IsFalse,
    IsNotFalse,
    IsUnknown,
    IsNotUnknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MinMaxOp {
    Greatest,
    Least,
}

/// SQLValueFunctionOp
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SvfOp {
    CurrentDate,
    CurrentTime,
    CurrentTimestamp,
    Localtime,
    Localtimestamp,
    CurrentRole,
    CurrentUser,
    User,
    SessionUser,
    CurrentCatalog,
    CurrentSchema,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Node {
    Const { ty: u32, typmod: i32, value: Datum },
    FuncExpr { funcid: u32, ret: u32, variadic: bool, format: CoercionForm, args: Vec<Node> },
    OpExpr { opno: u32, ret: u32, args: Vec<Node> },
    DistinctExpr { opno: u32, args: Vec<Node> },
    NullIfExpr { opno: u32, ret: u32, args: Vec<Node> },
    ScalarArrayOpExpr { opno: u32, use_or: bool, args: Vec<Node> },
    BoolExpr { op: BoolOp, args: Vec<Node> },
    RelabelType { arg: Box<Node>, ty: u32, typmod: i32, format: CoercionForm },
    CoerceViaIO { arg: Box<Node>, ty: u32, format: CoercionForm },
    /// to a domain, from its base type
    CoerceToDomain { arg: Box<Node>, ty: u32, format: CoercionForm },
    ArrayCoerceExpr { arg: Box<Node>, elem: Box<Node>, ty: u32, typmod: i32, format: CoercionForm },
    CollateExpr { arg: Box<Node>, collation: String },
    /// inputcollid of the node within, as far as it matters: what `what`, a
    /// function or an operator, takes for letters
    Collated { arg: Box<Node>, ctype: crate::collate::Ctype, what: &'static str, collation: u32 },
    CaseExpr { ty: u32, arg: Option<Box<Node>>, whens: Vec<(Node, Node)>, defresult: Box<Node> },
    CaseTestExpr { ty: u32, typmod: i32 },
    ArrayExpr { array_ty: u32, elem_ty: u32, elements: Vec<Node>, multidims: bool },
    CoalesceExpr { ty: u32, args: Vec<Node> },
    MinMaxExpr { ty: u32, op: MinMaxOp, args: Vec<Node> },
    SqlValueFunction { op: SvfOp, ty: u32, typmod: i32 },
    /// `flat`: a row is tested as one value (not argisrow)
    NullTest { arg: Box<Node>, is_null: bool, flat: bool },
    BooleanTest { arg: Box<Node>, kind: BoolTestType },
    /// Var: a column of the query's row (`levels_up` > 0: an enclosing
    /// query's row); the position is that of the binder's flat row
    Var { index: usize, levels_up: usize, ty: DataType },
    /// Param: $n (0-based), with the type the parameter has so far
    Param { index: usize, ty: DataType },
    /// SubscriptingRef: container[index] or container[lower:upper], of the
    /// element type
    SubscriptingRef { container: Box<Node>, subs: Vec<crate::ast::Sub<Node>>, ty: DataType },
    /// a field of a row
    FieldSelect { arg: Box<Node>, field: usize, name: String, ty: DataType },
    /// SubLink: EXISTS, EXPR, ARRAY and ANY (IN) sublinks over an analyzed
    /// subquery; `test` is the left operand of IN, already coerced
    SubLink { kind: crate::plan::SubLinkKind, test: Option<Box<Node>>, query: Box<crate::plan::Query>, ty: DataType },
    /// Aggref: an aggregate call. `args` and `order` are transformed but not
    /// yet coerced (the binder coerces them to the aggregate's transition
    /// input types); `declared` are the aggregate's argument types
    /// `direct`: aggdirectargs of an ordered-set aggregate, whose `args`
    /// are sorted as `order` says
    Aggref {
        aggfnoid: u32,
        name: String,
        direct: Option<Vec<Node>>,
        args: Vec<Node>,
        order: Vec<(Node, bool, bool)>,
        distinct: bool,
        filter: Option<Box<Node>>,
        declared: Vec<u32>,
        ret: u32,
    },
    /// an Aggref whose result is its state (AGGSPLIT_INITIAL_SERIAL), and
    /// the type of that
    Partial(Box<Node>, DataType),
    /// WindowFunc: a window function or an aggregate over a window;
    /// `winref` indexes the query's window definitions. Arguments are not
    /// yet coerced to `declared`
    WindowFunc {
        winfnoid: u32,
        name: String,
        args: Vec<Node>,
        filter: Option<Box<Node>>,
        winref: usize,
        winagg: bool,
        ignore_nulls: Option<bool>,
        declared: Vec<u32>,
        ret: u32,
    },
    /// RowExpr: ROW(...) or (a, b, ...), of type record
    /// `names`: the field names; `nullable`: see plan::RowInfo
    /// `ty`: record, or the composite type it is of
    RowExpr { args: Vec<Node>, explicit: bool, names: Vec<String>, nullable: bool, ty: u32, whole: Option<String> },
    /// RowCompareExpr: (a, b) < (c, d) and the other ordering operators;
    /// `eqs` are the pairwise = comparisons, `ops` the pairwise operator ones
    RowCompare { op: String, eqs: Vec<Node>, ops: Vec<Node> },
    /// An expression the binder built itself (aggregates, sublinks, and the
    /// other forms parse_expr.rs does not transform yet)
    Bound { expr: crate::plan::BExpr, ty: DataType },
    /// GroupingFunc: see BExpr::Grouping; `set`: the column of the number of
    /// the grouping set
    GroupingFunc { args: Vec<Node>, set: Option<usize>, masks: Vec<i32> },
    /// PARAM_SUBLINK: a column of the subquery in a SubLink's test
    SubValue { index: usize, ty: DataType },
    /// CoerceToDomainValue: VALUE in a domain's constraint
    DomainValue(DataType),
    /// one of the forms of SQL/JSON
    Json(Box<crate::sqljson::JsonNode>),
    /// EXPLAIN only: text such as (InitPlan expr_1).col1
    Raw(String, DataType),
    /// EXPLAIN only: an expression the plan node below has computed
    Below(Box<Node>),
    /// EXPLAIN only: (ANY test), the test naming the subplan
    Any(&'static str, Box<Node>),
    /// EXPLAIN only: a call whose function is known by name
    Call { name: String, args: Vec<Node> },
    /// EXPLAIN only: a window function over a window with a name
    Over { name: String, args: Vec<Node>, filter: Option<Box<Node>>, window: String, ty: DataType },
}

impl Node {
    pub fn call(name: String, args: Vec<Node>) -> Node {
        Node::Call { name, args }
    }

    /// Rebuild the tree from the top down: where `f` returns a node, it
    /// takes the place of the one given
    pub fn map(self, f: &mut dyn FnMut(&Node) -> Option<Node>) -> Node {
        if let Some(n) = f(&self) {
            return n;
        }
        fn one(b: Box<Node>, f: &mut dyn FnMut(&Node) -> Option<Node>) -> Box<Node> {
            Box::new(b.map(f))
        }
        fn all(v: Vec<Node>, f: &mut dyn FnMut(&Node) -> Option<Node>) -> Vec<Node> {
            v.into_iter().map(|n| n.map(f)).collect()
        }
        match self {
            n @ (Node::Const { .. } | Node::CaseTestExpr { .. } | Node::SqlValueFunction { .. } | Node::Var { .. } | Node::Param { .. } | Node::Bound { .. } | Node::DomainValue(_) | Node::Raw(..)) => n,
            Node::FuncExpr { funcid, ret, variadic, format, args } => Node::FuncExpr { funcid, ret, variadic, format, args: all(args, f) },
            Node::OpExpr { opno, ret, args } => Node::OpExpr { opno, ret, args: all(args, f) },
            Node::DistinctExpr { opno, args } => Node::DistinctExpr { opno, args: all(args, f) },
            Node::NullIfExpr { opno, ret, args } => Node::NullIfExpr { opno, ret, args: all(args, f) },
            Node::ScalarArrayOpExpr { opno, use_or, args } => Node::ScalarArrayOpExpr { opno, use_or, args: all(args, f) },
            Node::BoolExpr { op, args } => Node::BoolExpr { op, args: all(args, f) },
            Node::RelabelType { arg, ty, typmod, format } => Node::RelabelType { arg: one(arg, f), ty, typmod, format },
            Node::CoerceToDomain { arg, ty, format } => Node::CoerceToDomain { arg: one(arg, f), ty, format },
            Node::CoerceViaIO { arg, ty, format } => Node::CoerceViaIO { arg: one(arg, f), ty, format },
            Node::ArrayCoerceExpr { arg, elem, ty, typmod, format } => Node::ArrayCoerceExpr { arg: one(arg, f), elem, ty, typmod, format },
            Node::CollateExpr { arg, collation } => Node::CollateExpr { arg: one(arg, f), collation },
            Node::Collated { arg, ctype, what, collation } => Node::Collated { arg: one(arg, f), ctype, what, collation },
            Node::CaseExpr { ty, arg, whens, defresult } => Node::CaseExpr {
                ty,
                arg: arg.map(|a| one(a, f)),
                whens: whens.into_iter().map(|(a, b)| (a.map(f), b.map(f))).collect(),
                defresult: one(defresult, f),
            },
            Node::ArrayExpr { array_ty, elem_ty, elements, multidims } => Node::ArrayExpr { array_ty, elem_ty, elements: all(elements, f), multidims },
            Node::CoalesceExpr { ty, args } => Node::CoalesceExpr { ty, args: all(args, f) },
            Node::MinMaxExpr { ty, op, args } => Node::MinMaxExpr { ty, op, args: all(args, f) },
            Node::NullTest { arg, is_null, flat } => Node::NullTest { arg: one(arg, f), is_null, flat },
            Node::BooleanTest { arg, kind } => Node::BooleanTest { arg: one(arg, f), kind },
            Node::FieldSelect { arg, field, name, ty } => Node::FieldSelect { arg: one(arg, f), field, name, ty },
            Node::SubscriptingRef { container, subs, ty } => Node::SubscriptingRef { container: one(container, f), subs: subs.into_iter().map(|s| s.map(&mut |n| n.map(f))).collect(), ty },
            // the test belongs to the sublink
            n @ (Node::SubLink { .. } | Node::SubValue { .. }) => n,
            Node::Partial(x, ty) => Node::Partial(one(x, f), ty),
            Node::Aggref { aggfnoid, name, direct, args, order, distinct, filter, declared, ret } => Node::Aggref {
                aggfnoid,
                name,
                direct: direct.map(|d| all(d, f)),
                args: all(args, f),
                order: order.into_iter().map(|(n, d, l)| (n.map(f), d, l)).collect(),
                distinct,
                filter: filter.map(|x| one(x, f)),
                declared,
                ret,
            },
            Node::WindowFunc { winfnoid, name, args, filter, winref, winagg, ignore_nulls, declared, ret } => {
                Node::WindowFunc { winfnoid, name, args: all(args, f), filter: filter.map(|x| one(x, f)), winref, winagg, ignore_nulls, declared, ret }
            }
            Node::RowExpr { args, explicit, names, nullable, ty, whole } => Node::RowExpr { args: all(args, f), explicit, names, nullable, ty, whole },
            Node::RowCompare { op, eqs, ops } => Node::RowCompare { op, eqs: all(eqs, f), ops: all(ops, f) },
            Node::Json(j) => Node::Json(Box::new(j.map(f))),
            Node::Below(x) => Node::Below(one(x, f)),
            Node::Any(what, x) => Node::Any(what, one(x, f)),
            Node::GroupingFunc { args, set, masks } => Node::GroupingFunc { args: all(args, f), set, masks },
            Node::Call { name, args } => Node::Call { name, args: all(args, f) },
            Node::Over { name, args, filter, window, ty } => Node::Over { name, args: all(args, f), filter: filter.map(|x| one(x, f)), window, ty },
        }
    }
}

/// exprType()
pub fn expr_type(n: &Node) -> u32 {
    match n {
        Node::Const { ty, .. }
        | Node::RelabelType { ty, .. }
        | Node::CoerceViaIO { ty, .. }
        | Node::CoerceToDomain { ty, .. }
        | Node::ArrayCoerceExpr { ty, .. }
        | Node::CaseExpr { ty, .. }
        | Node::CaseTestExpr { ty, .. }
        | Node::CoalesceExpr { ty, .. }
        | Node::MinMaxExpr { ty, .. }
        | Node::SqlValueFunction { ty, .. } => *ty,
        Node::FuncExpr { ret, .. } | Node::OpExpr { ret, .. } | Node::NullIfExpr { ret, .. } => *ret,
        Node::RowExpr { ty, .. } => *ty,
        Node::Raw(_, ty) | Node::Over { ty, .. } | Node::DomainValue(ty) => ty.oid(),
        Node::Json(j) => j.ty(),
        Node::Below(x) => expr_type(x),
        Node::Any(..) => pgcat::BOOLOID,
        Node::GroupingFunc { .. } => 23,
        Node::Call { .. } => 0,
        Node::Aggref { ret, .. } | Node::WindowFunc { ret, .. } => *ret,
        Node::Partial(_, ty) => ty.oid(),
        Node::DistinctExpr { .. } | Node::ScalarArrayOpExpr { .. } | Node::BoolExpr { .. } | Node::NullTest { .. } | Node::BooleanTest { .. } | Node::RowCompare { .. } => {
            pgcat::BOOLOID
        }
        Node::CollateExpr { arg, .. } | Node::Collated { arg, .. } => expr_type(arg),
        Node::ArrayExpr { array_ty, .. } => *array_ty,
        Node::Var { ty, .. } | Node::Param { ty, .. } | Node::Bound { ty, .. } | Node::SubscriptingRef { ty, .. } | Node::FieldSelect { ty, .. } | Node::SubLink { ty, .. } | Node::SubValue { ty, .. } => ty.oid(),
    }
}

/// exprIsLengthCoercion(): a length coercion function call (a cast
/// function whose second argument is the int4 typmod); the typmod
pub fn length_coercion_typmod(n: &Node) -> Option<i32> {
    let Node::FuncExpr { format: CoercionForm::ExplicitCast | CoercionForm::ImplicitCast, args, .. } = n else { return None };
    match args.get(1) {
        Some(Node::Const { ty: 23, value: Datum::Int4(m), .. }) if args.len() >= 2 => Some(*m),
        _ => None,
    }
}

/// exprTypmod()
pub fn expr_typmod(n: &Node) -> i32 {
    match n {
        Node::Const { typmod, .. } | Node::RelabelType { typmod, .. } | Node::ArrayCoerceExpr { typmod, .. } | Node::CaseTestExpr { typmod, .. } => *typmod,
        Node::SqlValueFunction { typmod, ty, .. } => {
            // only the time types carry the precision
            if matches!(*ty, 1083 | 1266 | 1114 | 1184) { *typmod } else { -1 }
        }
        Node::FuncExpr { .. } => length_coercion_typmod(n).unwrap_or(-1),
        Node::CollateExpr { arg, .. } | Node::Collated { arg, .. } => expr_typmod(arg),
        Node::Json(j) => j.typmod(),
        Node::CaseExpr { ty, whens, defresult, .. } => {
            // all results the same type and typmod
            let t = expr_typmod(defresult);
            if t < 0 || expr_type(defresult) != *ty {
                return -1;
            }
            if whens.iter().all(|(_, r)| expr_type(r) == *ty && expr_typmod(r) == t) { t } else { -1 }
        }
        Node::CoalesceExpr { ty, args } | Node::MinMaxExpr { ty, args, .. } => {
            let Some(first) = args.first() else { return -1 };
            if expr_type(first) != *ty {
                return -1;
            }
            let t = expr_typmod(first);
            if t >= 0 && args.iter().all(|a| expr_type(a) == *ty && expr_typmod(a) == t) { t } else { -1 }
        }
        Node::NullIfExpr { args, .. } => args.first().map(expr_typmod).unwrap_or(-1),
        Node::Var { ty, .. } | Node::Param { ty, .. } | Node::Bound { ty, .. } | Node::SubscriptingRef { ty, .. } | Node::FieldSelect { ty, .. } | Node::SubLink { ty, .. } | Node::SubValue { ty, .. } => {
            crate::syscat::typmod_of(ty)
        }
        Node::ArrayExpr { elements, multidims, array_ty, elem_ty } => {
            // the elements agree on type and typmod
            let Some(first) = elements.first() else { return -1 };
            let t = expr_typmod(first);
            let common = if *multidims { *array_ty } else { *elem_ty };
            if t >= 0 && elements.iter().all(|e| expr_type(e) == common && expr_typmod(e) == t) { t } else { -1 }
        }
        _ => -1,
    }
}
