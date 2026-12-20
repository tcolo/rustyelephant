//! Analyzed expressions and plan nodes: the counterparts of
//! include/nodes/primnodes.h (Var, Const, OpExpr, FuncExpr, Aggref, ...)
//! and include/nodes/plannodes.h (SeqScan, NestLoop, Agg, Sort, Limit, ...).

use crate::types::{DataType, Datum};

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ArithOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Pow,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CmpOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

impl CmpOp {
    pub fn from_sql(op: &str) -> Option<CmpOp> {
        Some(match op {
            "=" => CmpOp::Eq,
            "<>" => CmpOp::Ne,
            "<" => CmpOp::Lt,
            "<=" => CmpOp::Le,
            ">" => CmpOp::Gt,
            ">=" => CmpOp::Ge,
            _ => return None,
        })
    }
}

/// Built-in scalar functions (a tiny pg_proc).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ScalarFunc {
    Lower,
    Upper,
    Length,
    Abs,
    Coalesce,
    NullIf,
    Concat,
    ConcatWs,
    /// date/time operators and functions
    Dt(crate::datetime_ops::DtOp),
    Substr,
    Btrim,
    Ltrim,
    Rtrim,
    Replace,
    Strpos,
    Left,
    Right,
    Repeat,
    Reverse,
    Lpad,
    Rpad,
    Round,
    Trunc,
    Floor,
    Ceil,
    Sqrt,
    Power,
    Exp,
    Ln,
    Log10,
    Mod,
    Sign,
    Greatest,
    Least,
    Random,
    Pi,
    Version,
    CurrentUser,
    CurrentDatabase,
    CurrentSchema,
    PgTypeof,
    Md5,
    InitCap,
    Chr,
    Ascii,
    SplitPart,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AggFunc {
    CountStar,
    Count,
    Sum,
    Avg,
    Min,
    Max,
    BoolAnd,
    BoolOr,
    StringAgg,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AggSpec {
    pub func: AggFunc,
    pub args: Vec<BExpr>,
    pub distinct: bool,
    /// FILTER (WHERE ...)
    pub filter: Option<BExpr>,
    /// type of the first argument (for sum/min/max result typing)
    pub arg_type: DataType,
    pub result_type: DataType,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SubLinkKind {
    Exists,
    /// expr IN (subquery), with comparison already resolved
    Any,
    Scalar,
}

/// An analyzed, typed expression.
#[derive(Debug, Clone, PartialEq)]
pub enum BExpr {
    Const(Datum),
    /// column of the current input row
    Column(usize),
    /// column of an enclosing query's row (correlated subquery):
    /// `levels_up` = 1 is the immediately enclosing query.
    OuterColumn { levels_up: usize, index: usize },
    /// $n (0-based index)
    Param(usize),
    Arith { op: ArithOp, ty: DataType, left: Box<BExpr>, right: Box<BExpr> },
    Neg { ty: DataType, expr: Box<BExpr> },
    Cmp { op: CmpOp, left: Box<BExpr>, right: Box<BExpr> },
    Concat(Box<BExpr>, Box<BExpr>),
    And(Box<BExpr>, Box<BExpr>),
    Or(Box<BExpr>, Box<BExpr>),
    Not(Box<BExpr>),
    IsNull { expr: Box<BExpr>, negated: bool },
    IsBool { expr: Box<BExpr>, value: Option<bool>, negated: bool },
    IsDistinct { left: Box<BExpr>, right: Box<BExpr>, negated: bool },
    InList { expr: Box<BExpr>, list: Vec<BExpr>, negated: bool },
    Like { expr: Box<BExpr>, pattern: Box<BExpr>, case_insensitive: bool, negated: bool },
    Case { whens: Vec<(BExpr, BExpr)>, else_expr: Option<Box<BExpr>> },
    Cast { expr: Box<BExpr>, from: DataType, to: DataType, explicit: bool },
    Func { func: ScalarFunc, args: Vec<BExpr>, ty: DataType },
    SubLink { kind: SubLinkKind, plan: Box<Query>, test: Option<Box<BExpr>>, negated: bool },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum JoinType {
    Inner,
    Left,
    Right,
    Full,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SortKey {
    pub expr: BExpr,
    pub desc: bool,
    pub nulls_first: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Plan {
    /// One row with no columns (SELECT without FROM)
    Result,
    SeqScan { table: String },
    SubqueryScan { query: Box<Query> },
    NestLoop { join: JoinType, left: Box<Plan>, right: Box<Plan>, qual: Option<BExpr>, left_width: usize, right_width: usize },
    Filter { input: Box<Plan>, qual: BExpr },
    /// Output row = group keys followed by aggregate results.
    /// With no group keys, always yields exactly one row (plain aggregation).
    Agg { input: Box<Plan>, group_keys: Vec<BExpr>, aggs: Vec<AggSpec> },
    Project { input: Box<Plan>, exprs: Vec<BExpr> },
    /// DISTINCT over the first `width` columns
    Unique { input: Box<Plan>, width: usize },
    Sort { input: Box<Plan>, keys: Vec<SortKey> },
    Limit { input: Box<Plan>, limit: Option<BExpr>, offset: Option<BExpr> },
    SetOp { op: crate::ast::SetOp, all: bool, left: Box<Plan>, right: Box<Plan> },
    /// Keep only the first `width` columns (drop resjunk sort columns)
    Trim { input: Box<Plan>, width: usize },
    /// Scan of the table's primary-key tree restricted to key ranges
    /// (one per IN-list value); the original WHERE stays as a Filter above.
    IndexScan { table: String, index: String, ranges: Vec<KeyRangeExpr> },
    /// Nested loop whose inner side is a primary-key lookup with keys
    /// computed from the outer row (a parameterized index scan).
    IndexNestLoop {
        join: JoinType,
        left: Box<Plan>,
        table: String,
        index: String,
        /// one expression per primary-key column, over the left row
        keys: Vec<BExpr>,
        qual: Option<BExpr>,
        left_width: usize,
        right_width: usize,
    },
}

/// Range on a primary key: equal values for a leading prefix of the key
/// columns, then optional bounds on the next column. Expressions are
/// constant for one execution of the scan (constants, parameters, outer
/// references).
#[derive(Debug, Clone, PartialEq)]
pub struct KeyRangeExpr {
    pub prefix: Vec<BExpr>,
    /// (bound, inclusive)
    pub lower: Option<(BExpr, bool)>,
    pub upper: Option<(BExpr, bool)>,
}

/// An analyzed query with its output description.
#[derive(Debug, Clone, PartialEq)]
pub struct Query {
    pub plan: Plan,
    pub columns: Vec<OutputColumn>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OutputColumn {
    pub name: String,
    pub ty: DataType,
    /// source table oid / attnum for RowDescription, when it is a plain column
    pub table_oid: Option<u32>,
    pub attnum: Option<i16>,
}
