//! Analyzed expressions and plan nodes: the counterparts of
//! include/nodes/primnodes.h (Var, Const, OpExpr, FuncExpr, Aggref, ...)
//! and include/nodes/plannodes.h (SeqScan, NestLoop, Agg, Sort, Limit, ...).
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CmpOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

impl CmpOp {
    /// Is the comparison true, if this is how its operands compare?
    pub fn holds(self, o: std::cmp::Ordering) -> bool {
        match self {
            CmpOp::Eq => o.is_eq(),
            CmpOp::Ne => o.is_ne(),
            CmpOp::Lt => o.is_lt(),
            CmpOp::Le => o.is_le(),
            CmpOp::Gt => o.is_gt(),
            CmpOp::Ge => o.is_ge(),
        }
    }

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

/// pseudorandomfuncs.c
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum RandomOp {
    Double,
    Normal,
    /// also of dates and timestamps
    IntRange,
    NumericRange,
    ArrayShuffle,
    ArraySample,
    Setseed,
}

/// Built-in scalar functions (a tiny pg_proc).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ScalarFunc {
    Lower,
    CaseFold,
    Upper,
    Length,
    Abs,
    Coalesce,
    NullIf,
    Concat,
    ConcatWs,
    /// date/time operators and functions
    Dt(crate::datetime_ops::DtOp),
    /// int.c / int8.c functions (adt::int)
    Int(crate::adt::int::IntOp),
    /// hash support functions (adt::hashfn)
    Hash(crate::adt::hashfn::HashOp),
    /// numeric.c functions (numeric::input)
    Num(crate::numeric::NumOp),
    /// float.c functions (adt::float)
    Float(crate::adt::float::FloatOp),
    /// random(), random_normal(), random(min, max), setseed()
    Random(RandomOp),
    /// varlena.c text functions (adt::varlena)
    Text(crate::adt::varlena::TextOp),
    /// regexp.c functions (adt::regexp)
    Regexp(crate::adt::regexp::RegexpOp),
    /// varbit.c functions (adt::varbit)
    Bit(crate::adt::varbit::BitOp),
    Bytea(crate::adt::bytea::ByteaOp),
    Json(crate::adt::json::JsonOp),
    JsonPath(crate::adt::jsonpath_exec::PathOp),
    Basic(crate::adt::basic::BasicOp),
    TsVector(crate::adt::tsvector::VectorOp),
    TsQuery(crate::adt::tsquery::QueryOp),
    Misc(crate::adt::misc::MiscOp),
    Range(crate::adt::rangetypes::RangeOp),
    /// parts of arrays, and the operators between arrays (adt::arrays)
    Array(crate::adt::arrays::ArrayOp),
    /// geo_ops.c functions (adt::geo)
    Geo(crate::adt::geo::GeoOp),
    /// a transition or final function of an aggregate, called by itself
    /// (its oid)
    Transition(u32),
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
    /// log(base, x) on numeric
    Log,
    Mod,
    Sign,
    Greatest,
    Least,
    Pi,
    Version,
    CurrentUser,
    SessionUser,
    CurrentDatabase,
    CurrentSchema,
    PgTypeof,
    Md5,
    InitCap,
    Ascii,
    SplitPart,
}

/// A frame bound with its bound offset expression
#[derive(Debug, Clone, PartialEq)]
pub enum FrameBoundSpec {
    UnboundedPreceding,
    Preceding(BExpr),
    CurrentRow,
    Following(BExpr),
    UnboundedFollowing,
}

#[derive(Debug, Clone, PartialEq)]
pub struct WindowFrame {
    pub mode: crate::ast::FrameMode,
    pub start: FrameBoundSpec,
    pub end: FrameBoundSpec,
    pub exclude: crate::ast::FrameExclude,
}

/// WindowClause: partitioning, ordering and framing of a window
#[derive(Debug, Clone, PartialEq)]
pub struct WindowClause {
    pub name: Option<String>,
    pub partition: Vec<BExpr>,
    pub order: Vec<SortKey>,
    pub frame: WindowFrame,
    /// conditions on its functions' values, over the node's output row:
    /// what the query wants of them (runCondition)
    pub run: Vec<BExpr>,
}

/// windowfuncs.c's functions, or an aggregate run over the frame
#[derive(Debug, Clone, PartialEq)]
pub enum WinKind {
    RowNumber,
    Rank,
    DenseRank,
    PercentRank,
    CumeDist,
    Ntile,
    Lag,
    Lead,
    FirstValue,
    LastValue,
    NthValue,
    Agg(Box<AggSpec>),
}

/// WindowFunc
#[derive(Debug, Clone, PartialEq)]
pub struct WinFunc {
    pub kind: WinKind,
    /// index of its window clause
    pub winref: usize,
    pub args: Vec<BExpr>,
    pub filter: Option<BExpr>,
    /// RESPECT (false) / IGNORE (true) NULLS
    pub ignore_nulls: Option<bool>,
    pub ty: DataType,
}

/// AggSplit
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum Split {
    #[default]
    Simple,
    /// AGGSPLIT_INITIAL_SERIAL: the result is the state
    Partial,
    /// AGGSPLIT_FINAL_DESERIAL: the argument is such a state
    Final,
    /// no aggregate, but the value of a column that depends on the GROUP BY
    /// keys
    Column,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AggSpec {
    pub split: Split,
    /// pg_aggregate's transition and final functions (node_agg)
    pub def: crate::node_agg::AggDef,
    /// the direct arguments of an ordered-set aggregate, over the GROUP BY
    /// columns
    pub direct: Vec<BExpr>,
    /// it has WITHIN GROUP: `order` are the arguments, and its functions
    /// sort them, not the executor
    pub within: bool,
    pub args: Vec<BExpr>,
    pub distinct: bool,
    /// FILTER (WHERE ...)
    pub filter: Option<BExpr>,
    /// ORDER BY inside the call: inputs are fed in this order
    pub order: Vec<SortKey>,
    /// type of the first argument (for sum/min/max result typing)
    pub arg_type: DataType,
    pub result_type: DataType,
}

impl AggSpec {
    /// Does it want its input sorted, because of ORDER BY or DISTINCT?
    pub fn sorts(&self) -> bool {
        !self.within && (self.distinct || !self.order.is_empty())
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SubLinkKind {
    Exists,
    /// expr IN (subquery), of values that are compared as they are; a Row
    /// of them if the subquery has several columns
    Any,
    Scalar,
    /// the first value of an index, for min() or max()
    MinMax,
    /// ARRAY(subquery)
    Array,
    /// ... op ANY (subquery), ... op ALL (subquery): `test` is the condition
    /// on each of its rows, whose columns are SubValues
    AnyTest,
    AllTest,
    /// (a, b) op (subquery): ROWCOMPARE_SUBLINK, a test on its only row
    RowCompare,
    /// EXISTS as a hashed subplan: `test` is a Row of the outer query's
    /// keys, looked up among the rows of the (uncorrelated) subquery
    HashExists,
}

/// An analyzed, typed expression.
#[derive(Debug, Clone, PartialEq)]
pub enum BExpr {
    /// tableoid of the row that a statement changes, if that can be one of
    /// several tables
    TableOid,
    /// the key of the row that a statement changes, for its ctid
    Ctid,
    Const(Datum),
    /// a condition of row-level security: those of a lower level are
    /// evaluated first, and before the statement's own unless these cannot
    /// tell anything about the row (RestrictInfo.security_level)
    Secure { level: u32, expr: Box<BExpr> },
    /// column of the current input row
    Column(usize),
    /// column of an enclosing query's row (correlated subquery):
    /// `levels_up` = 1 is the immediately enclosing query.
    OuterColumn { levels_up: usize, index: usize },
    /// $n (0-based index)
    Param(usize),
    Arith { op: ArithOp, ty: DataType, left: Box<BExpr>, right: Box<BExpr> },
    Neg { ty: DataType, expr: Box<BExpr> },
    /// a function or an operator whose collation is not the database's:
    /// see Node::Collated
    Collated { expr: Box<BExpr>, ctype: crate::collate::Ctype, what: &'static str },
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
    /// CoerceToDomain: the value passes the constraints
    Domain { expr: Box<BExpr>, checks: crate::domains::Checks },
    Func { func: ScalarFunc, args: Vec<BExpr>, ty: DataType },
    SubLink { kind: SubLinkKind, plan: std::sync::Arc<Query>, test: Option<Box<BExpr>>, negated: bool },
    /// ARRAY[a, b, ...]
    ArrayCons { items: Vec<BExpr>, elem: DataType },
    /// array[index]
    Subscript { expr: Box<BExpr>, index: Box<BExpr> },
    /// a field of a row
    Field { expr: Box<BExpr>, index: usize },
    /// the row with other values in some fields
    FieldStore { expr: Box<BExpr>, index: usize, value: Box<BExpr>, typ: u32 },
    /// the array with another value at an index
    /// (elem_oid 0: part of a geometric value)
    ElementStore { expr: Box<BExpr>, index: Box<BExpr>, value: Box<BExpr>, elem_oid: u32 },
    /// row IS NULL: every field is; row IS NOT NULL: no field is
    RowIsNull { expr: Box<BExpr>, not: bool },
    /// left op ANY/ALL (array)
    ScalarArrayOp { op: CmpOp, left: Box<BExpr>, right: Box<BExpr>, all: bool },
    /// the same for other operators: `test` of the row (left, element)
    ArrayTest { left: Box<BExpr>, right: Box<BExpr>, test: Box<BExpr>, all: bool },
    /// POSIX regular expression match: ~ ~* !~ !~*
    Regex { expr: Box<BExpr>, pattern: Box<BExpr>, case_insensitive: bool, negated: bool },
    /// functions that need the catalog (pg_get_indexdef, format_type, ...)
    /// and array functions
    Cat { func: crate::syscat::CatFunc, args: Vec<BExpr>, ty: DataType },
    /// set-returning function in a select list (only at the top of a
    /// target expression; Project expands it)
    SrfCall { func: crate::syscat::Srf, args: Vec<BExpr> },
    /// ROW(a, b, ...): a record value
    Row(Vec<BExpr>, RowInfo),
    /// a value of type `ty` turned into json, jsonb or an object key
    /// (to_json, json_build_object, ...)
    JsonConv { conv: crate::adt::json::Conv, args: Vec<BExpr>, ty: DataType },
    /// one of the forms of SQL/JSON, of type `ty`
    SqlJson { op: std::sync::Arc<crate::sqljson::JsonOp>, args: Vec<BExpr>, ty: DataType },
    /// the k-th window function result, which the WindowAgg node appends
    /// to its input row (from the end of the row)
    WindowRef(usize),
    /// GROUPING(): its value for each grouping set, whose number `set` is.
    /// The arguments are only there to be shown
    Grouping { set: Box<BExpr>, masks: std::sync::Arc<Vec<i32>>, args: Vec<BExpr> },
    /// PARAM_SUBLINK: a column of the row that a SubLink's test looks at
    SubValue(usize),
    /// a row comparison: the first pair whose `eqs` comparison is not true
    /// decides, by its `ops` comparison (NULL if the = was NULL); all equal:
    /// `or_equal`
    RowCompare { eqs: Vec<BExpr>, ops: Vec<BExpr>, or_equal: bool },
    /// a call of a user's function
    UserFn { call: std::sync::Arc<crate::functions::Call>, args: Vec<BExpr> },
    /// an expression whose errors carry an error context line (the body of
    /// a SQL function that PostgreSQL would run as a function, not inline)
    Context { expr: Box<BExpr>, context: String },
}

#[derive(Debug, Clone, PartialEq)]
pub struct RowInfo {
    pub desc: crate::types::RowDesc,
    /// the whole row of a relation on the nullable side of an outer join:
    /// NULL when the join found no row (every column is NULL)
    pub nullable: bool,
    /// the composite type it is of (0: a record)
    pub typ: u32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum JoinType {
    Inner,
    Left,
    Right,
    Full,
    /// rows of the left side with a match, once each, and the first match
    Semi,
    /// those without a match; the columns of the right side are NULL
    Anti,
    /// the same for the rows of the right side
    RightSemi,
    RightAnti,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SortKey {
    pub expr: BExpr,
    pub desc: bool,
    pub nulls_first: bool,
    pub collation: SortCollation,
}

/// The collation of a sort key where it is not that of its type, for
/// EXPLAIN. All texts have one order, so keys are the same without it
#[derive(Debug, Clone, Copy, Default)]
pub struct SortCollation(pub u32);

impl PartialEq for SortCollation {
    fn eq(&self, _: &SortCollation) -> bool {
        true
    }
}

/// A relation in FROM as the query names it (for EXPLAIN)
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Rel {
    pub alias: String,
    /// the table, function or WITH query
    pub name: String,
    pub system: bool,
    /// the result of a data-modifying WITH query
    pub cte: bool,
    pub cols: Vec<(String, DataType)>,
    /// its virtual generated columns, until they are expanded
    pub virt: crate::generated::Virtual,
    /// a view with security_barrier
    pub barrier: bool,
    /// how many subqueries around it became part of the query (EXPLAIN
    /// counts them)
    pub pulled: usize,
    /// which columns are read (None: all); a scan can leave the others NULL
    pub keep: Option<std::sync::Arc<[bool]>>,
    /// the columns that joins and what is above them read, in the order of
    /// PostgreSQL's target list (for EXPLAIN)
    pub tlist: Option<std::sync::Arc<[usize]>>,
    /// of the statement that a rule changed
    pub rule: bool,
    /// several processes share the scan (parallel_aware): how many workers
    /// are planned
    pub parallel: u32,
    /// WHERE CURRENT OF this cursor (for EXPLAIN). In the plan of a cursor:
    /// the key of its rows is only for the cursor
    pub current: Option<std::sync::Arc<str>>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Plan {
    /// The rows of the tables that inherit from one, or of its partitions,
    /// as rows of that table
    Append(Box<Append>),
    /// One row with no columns (SELECT without FROM)
    Result,
    SeqScan { table: String, rel: std::sync::Arc<Rel> },
    SubqueryScan { query: Box<Query>, rel: std::sync::Arc<Rel> },
    /// A join whose right side reads the rows of the left one: LATERAL. The
    /// row that references of it see (of the subqueries in it as their
    /// enclosing query's row, of its functions as their own) is the row that
    /// this join is itself given that way, or `base` NULLs, and then the row
    /// of the left side
    Lateral { join: JoinType, left: Box<Plan>, right: Box<Plan>, qual: Option<BExpr>, base: usize, left_width: usize, right_width: usize },
    NestLoop { join: JoinType, left: Box<Plan>, right: Box<Plan>, qual: Option<BExpr>, left_width: usize, right_width: usize, method: Method },
    Filter { input: Box<Plan>, qual: BExpr },
    /// a qual that does not depend on the input's rows: checked once,
    /// before the input runs (Result with a One-Time Filter)
    OneTimeFilter { input: Box<Plan>, qual: BExpr },
    /// Output row = group keys followed by aggregate results.
    /// With no group keys, always yields exactly one row (plain aggregation).
    /// `sets`: the keys of each grouping set. The others are NULL in its
    /// rows, and the last key is not one: it is the number of the set.
    Agg { input: Box<Plan>, group_keys: Vec<BExpr>, sets: Vec<Vec<usize>>, aggs: Vec<AggSpec>, how: Grouping },
    /// WindowAgg nodes (one per window clause, in processing order)
    /// `sorted`: the input is in the order that the first one wants
    WindowAgg { input: Box<Plan>, windows: Vec<WindowClause>, funcs: Vec<WinFunc>, sorted: bool },
    Project { input: Box<Plan>, exprs: Vec<BExpr> },
    /// DISTINCT over the first `width` columns
    Unique { input: Box<Plan>, width: usize },
    /// DISTINCT ON: the first row (in the input's order) of each group of
    /// equal `keys` columns
    /// `sorted`: rows with equal keys come together
    DistinctOn { input: Box<Plan>, keys: Vec<usize>, sorted: bool },
    /// `presorted`: the input is in the order of so many of the keys
    /// `keep`: the columns that are read above, or by the keys; the others
    /// are not kept (None: all)
    Sort { input: Box<Plan>, keys: Vec<SortKey>, presorted: usize, keep: Kept },
    Limit { input: Box<Plan>, limit: Option<BExpr>, offset: Option<BExpr> },
    SetOp { op: crate::ast::SetOp, all: bool, left: Box<Plan>, right: Box<Plan>, by: SetBy },
    /// precomputed rows (system catalog relations)
    Values { rows: Vec<Vec<Datum>>, rel: std::sync::Arc<Rel> },
    /// VALUES lists: one row of expressions each
    ValuesScan { rows: Vec<Vec<BExpr>> },
    /// set-returning function in FROM; arguments may reference outer rows
    FunctionScan { func: crate::syscat::Srf, args: Vec<BExpr>, ordinality: bool, rel: std::sync::Arc<Rel> },
    /// a function in FROM whose arguments use the FROM items before it
    /// (implicitly LATERAL): its arguments are evaluated against each row
    /// of `left`, whose columns come first
    /// `outer`: LEFT JOIN LATERAL, whose rows without a match (of `qual`)
    /// get `width` NULLs
    LateralFunction { left: Box<Plan>, func: crate::syscat::Srf, args: Vec<BExpr>, ordinality: bool, qual: Option<BExpr>, outer: bool, width: usize, rel: std::sync::Arc<Rel> },
    /// LockRows: lock the rows each row of the input comes from, or leave it
    /// out
    /// `alone`: a WITH query, of which no other rows may be locked than those
    /// it gives
    LockRows { input: Box<Plan>, marks: Vec<RowMark>, alone: bool },
    /// Keep only the first `width` columns (drop resjunk sort columns)
    Trim { input: Box<Plan>, width: usize },
    /// RecursiveUnion: the non-recursive term, then the recursive term run
    /// again over the rows the last round produced (the work table `id`)
    /// until it produces none; UNION (not ALL) drops rows already seen
    RecursiveUnion { id: usize, all: bool, nonrec: Box<Plan>, rec: Box<Plan> },
    /// WorkTableScan: the rows of the current round of RecursiveUnion `id`
    WorkTableScan { id: usize, rel: std::sync::Arc<Rel> },
    /// The query of a WITH clause whose queries `ctes` run once, when the
    /// first CteScan reads them
    With { ctes: Vec<WithQuery>, input: Box<Plan> },
    /// CteScan: the rows of such a query
    /// `up`: how many query levels above is the WITH clause (while the query
    /// is analyzed); `correlated`: as the query it reads; `rows`: how many
    /// there may be
    CteScan { id: usize, up: usize, correlated: bool, rows: Option<f64>, rel: std::sync::Arc<Rel> },
    /// Scan of the table's primary-key tree restricted to key ranges
    /// (one per IN-list value); the original WHERE stays as a Filter above.
    /// `tree`: a bitmap scan by several indexes (or by one that not the
    /// whole condition is for); `index` and `ranges` are empty then
    IndexScan { table: String, index: String, ranges: Vec<KeyRangeExpr>, rel: std::sync::Arc<Rel>, order: ScanOrder, only: bool, tree: Option<std::sync::Arc<BitmapTree>> },
    /// Nested loop whose inner side is a primary-key lookup with keys
    /// computed from the outer row (a parameterized index scan).
    IndexNestLoop {
        join: JoinType,
        left: Box<Plan>,
        table: String,
        index: String,
        /// one expression per key column, over the left row; several
        /// alternatives for conditions joined by OR
        keys: Vec<Vec<BExpr>>,
        /// bounds of the key column after those, over the left row, too
        lower: Option<(BExpr, bool)>,
        upper: Option<(BExpr, bool)>,
        /// what other access methods look for, over the left row
        search: Vec<crate::gist::SearchExpr>,
        /// the conditions of the inner scan, over the joined row
        own: Option<BExpr>,
        /// what the inner scan found is kept for rows with the same values
        memo: Option<std::sync::Arc<Memo>>,
        /// what else the join checks
        qual: Option<BExpr>,
        left_width: usize,
        right_width: usize,
        rel: std::sync::Arc<Rel>,
        /// shown as a bitmap scan
        bitmap: bool,
        /// an outer row has a match at most
        unique: bool,
        tlist: Tlist,
        /// an index-only scan: see `Plan::IndexScan`
        only: bool,
        /// how many times it is planned to look (None: as many as rows are
        /// expected of the relations whose values it takes)
        loops: Option<f64>,
    },
    /// The same for a table with partitions: an Append for each row of the
    /// left side
    PartNestLoop(Box<PartNestLoop>),
    Gather(Box<Gather>),
}

impl Plan {
    /// The plans right below this one. (Not those of subqueries in
    /// expressions)
    pub fn inputs(&self) -> Vec<&Plan> {
        match self {
            Plan::Append(a) => a.parts.iter().map(|p| &p.plan).collect(),
            Plan::SubqueryScan { query, .. } => vec![&query.plan],
            Plan::Lateral { left, right, .. } | Plan::NestLoop { left, right, .. } | Plan::SetOp { left, right, .. } => vec![left, right],
            Plan::RecursiveUnion { nonrec, rec, .. } => vec![nonrec, rec],
            Plan::IndexNestLoop { left, .. } | Plan::LateralFunction { left, .. } => vec![left],
            Plan::PartNestLoop(j) => vec![&j.left, &j.right.plan],
            Plan::With { ctes, input } => ctes.iter().map(|c| &c.query.plan).chain([&**input]).collect(),
            Plan::Gather(g) => vec![&g.input],
            Plan::Filter { input, .. }
            | Plan::OneTimeFilter { input, .. }
            | Plan::Agg { input, .. }
            | Plan::WindowAgg { input, .. }
            | Plan::Project { input, .. }
            | Plan::Unique { input, .. }
            | Plan::DistinctOn { input, .. }
            | Plan::Sort { input, .. }
            | Plan::Limit { input, .. }
            | Plan::LockRows { input, .. }
            | Plan::Trim { input, .. } => vec![input],
            Plan::Result | Plan::SeqScan { .. } | Plan::Values { .. } | Plan::ValuesScan { .. } | Plan::FunctionScan { .. } | Plan::WorkTableScan { .. } | Plan::CteScan { .. } | Plan::IndexScan { .. } => vec![],
        }
    }

    /// The expressions of this node itself
    pub fn exprs(&self) -> Vec<&BExpr> {
        match self {
            Plan::ValuesScan { rows } => rows.iter().flatten().collect(),
            Plan::FunctionScan { args, .. } => args.iter().collect(),
            Plan::LateralFunction { args, qual, .. } => args.iter().chain(qual).collect(),
            Plan::Lateral { qual, .. } => qual.iter().collect(),
            Plan::NestLoop { qual, method, .. } => match method {
                Method::Merge(m) => qual.iter().chain(m.keys.iter().flat_map(|k| [&k.left, &k.right])).collect(),
                _ => qual.iter().collect(),
            },
            Plan::Filter { qual, .. } | Plan::OneTimeFilter { qual, .. } => vec![qual],
            Plan::Append(a) => a.steps.iter().flat_map(|s| &s.quals).collect(),
            Plan::Agg { group_keys, aggs, .. } => group_keys.iter().chain(aggs.iter().flat_map(|a| a.direct.iter().chain(&a.args).chain(&a.filter).chain(a.order.iter().map(|k| &k.expr)))).collect(),
            Plan::WindowAgg { windows, funcs, .. } => windows
                .iter()
                .flat_map(|w| {
                    let bounds = [&w.frame.start, &w.frame.end].into_iter().filter_map(|b| if let FrameBoundSpec::Preceding(x) | FrameBoundSpec::Following(x) = b { Some(x) } else { None });
                    w.partition.iter().chain(w.order.iter().map(|k| &k.expr)).chain(bounds)
                })
                .chain(funcs.iter().flat_map(|f| f.args.iter().chain(&f.filter)))
                .collect(),
            Plan::Project { exprs, .. } => exprs.iter().collect(),
            Plan::Sort { keys, .. } => keys.iter().map(|k| &k.expr).collect(),
            Plan::Limit { limit, offset, .. } => limit.iter().chain(offset).collect(),
            Plan::IndexScan { ranges, tree, .. } => ranges.iter().flat_map(|r| r.exprs()).chain(tree.iter().flat_map(|t| t.exprs())).collect(),
            Plan::PartNestLoop(j) => j.given.iter().chain(&j.qual).chain(j.memo.iter().flat_map(|m| &m.keys)).collect(),
            Plan::IndexNestLoop { keys, lower, upper, search, own, memo, qual, .. } => keys
                .iter()
                .flatten()
                .chain(lower.iter().chain(upper).map(|b| &b.0))
                .chain(search.iter().map(|s| &s.value))
                .chain(own)
                .chain(qual)
                .chain(memo.iter().flat_map(|m| &m.keys))
                .collect(),
            _ => vec![],
        }
    }
}

/// A query of WITH that is not made a part of the one that reads it
/// (SS_process_ctes())
#[derive(Debug, Clone, PartialEq)]
pub struct WithQuery {
    pub id: usize,
    pub name: String,
    pub query: std::sync::Arc<Query>,
    /// it reads rows of queries around the WITH clause: it runs again when
    /// that does
    pub correlated: bool,
    /// its rows are kept, for the next one who reads them
    pub keep: bool,
    /// all of it runs at once. Otherwise only so much as is read; but who
    /// wants more than that later runs it again up to there, which must not
    /// show
    pub whole: bool,
}

/// Columns of rows that wait in memory or on disk (None: all of them)
pub type Kept = Option<std::sync::Arc<Vec<usize>>>;

/// ExecChooseHashTableSize(), and the columns of the joined row that are read
#[derive(Debug, Clone, PartialEq)]
pub struct HashPlan {
    pub buckets: u32,
    pub batches: u32,
    pub unique: bool,
    pub tlist: Tlist,
    pub keep: Kept,
    /// Parallel Hash: so many workers and the leader make one table together
    pub parallel: u32,
}

/// How the groups of an aggregation are found
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Grouping {
    /// the input is sorted by the keys (and by what ordered aggregates want
    /// after them): each group's rows come together
    pub sorted: bool,
    /// the keys that matter, in that order (None: all, not planned)
    pub by: Option<Vec<usize>>,
    /// of groups without aggregates: are they those of one worker or
    /// partition, or what takes these together?
    pub split: Split,
}

/// Memoize
#[derive(Debug, Clone, PartialEq)]
pub struct Memo {
    /// the values that the inner side depends on, over the left row
    pub keys: Vec<BExpr>,
    /// (EXPLAIN says so)
    pub binary: bool,
    /// how many bytes it may keep
    pub limit: f64,
}

/// The columns of a join's rows that are read above it, as EXPLAIN shows
/// them (None: not known)
pub type Tlist = Option<std::sync::Arc<[usize]>>;

impl Method {
    pub fn tlist(&self) -> &Tlist {
        match self {
            Method::Auto => &None,
            Method::Loop { tlist, .. } => tlist,
            Method::Hash(h) => &h.tlist,
            Method::Merge(m) => &m.tlist,
        }
    }

    pub fn unique(&self) -> bool {
        match self {
            Method::Auto => false,
            Method::Loop { unique, .. } => *unique,
            Method::Hash(h) => h.unique,
            Method::Merge(m) => m.unique,
        }
    }
}

/// How a join of two plans runs
#[derive(Debug, Clone, PartialEq, Default)]
pub enum Method {
    /// not planned: hashed if it can be
    #[default]
    Auto,
    /// `keep`: EXPLAIN shows that the inner rows are kept (Materialize)
    /// `unique`: an outer row has a match at most (inner_unique)
    Loop { keep: bool, unique: bool, tlist: Tlist },
    Hash(std::sync::Arc<HashPlan>),
    /// both sides are in the order of the keys
    Merge(std::sync::Arc<Merge>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Merge {
    pub keys: Vec<MergeKey>,
    /// a Materialize node on the inner side
    pub keep: bool,
    pub unique: bool,
    pub tlist: Tlist,
}

/// left = right, each over the rows of its side
#[derive(Debug, Clone, PartialEq)]
pub struct MergeKey {
    pub left: BExpr,
    pub right: BExpr,
    pub desc: bool,
}

/// The order in which an index scan gives the rows
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ScanOrder {
    /// that of the table: a bitmap scan
    #[default]
    Table,
    Forward,
    Backward,
    /// that of distances (gist::Strategy::Near)
    Near,
}

/// What an Append adds to each row
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tag {
    /// the oid of the table it comes from
    Oid,
    /// this, and its key there, as a record
    Key,
}

/// How equal rows of a set operation are found
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct SetBy {
    pub width: usize,
    /// grouping_is_hashable(), grouping_is_sortable()
    pub hash: bool,
    pub sort: bool,
    /// INTERSECT and EXCEPT: both sides are in the order of their columns
    pub sorted: bool,
}

/// `Plan::PartNestLoop`
#[derive(Debug, Clone, PartialEq)]
pub struct PartNestLoop {
    pub join: JoinType,
    pub left: Plan,
    /// a query of its own: the row of the left side is that of the query
    /// above
    pub right: Query,
    /// what the right side found is kept for rows with the same values
    pub memo: Option<std::sync::Arc<Memo>>,
    /// the conditions of the join that the partitions check, over the
    /// joined row
    pub given: Option<BExpr>,
    /// and the others
    pub qual: Option<BExpr>,
    pub left_width: usize,
    pub right_width: usize,
    /// an outer row has a match at most
    pub unique: bool,
    pub tlist: Tlist,
    /// how many times it is planned to read each part
    pub loops: Vec<f64>,
    /// how many rows of the table are expected without those conditions
    pub rows: f64,
}

/// Append, and what expand_inherited_rtentry() and partprune.c know of it
#[derive(Debug, Clone, PartialEq)]
pub struct Append {
    pub parts: Vec<AppendPart>,
    /// the table that the query names
    pub rel: std::sync::Arc<Rel>,
    pub tag: Tag,
    /// the partitioned tables above the parts
    pub steps: Vec<PruneStep>,
    /// parts that were left out when the values of the conditions were known
    pub removed: usize,
    /// not of a table: joins of the partitions of several
    pub joined: Option<Box<Joined>>,
    /// the order of its rows, which each part has
    pub order: Vec<SortKey>,
    /// MergeAppend: the parts are merged (otherwise the rows of a part all
    /// come before those of the next one)
    pub merge: bool,
    /// of a partition that has partitions itself, below another Append
    pub within: bool,
    /// the tables of a UNION ALL (pull_up_simple_union_all()); `rel` has the
    /// names of the first one's columns
    pub arms: bool,
    /// Parallel Append: its processes divide the parts among them. The first
    /// `alone` are each run by one of them, the others by all
    pub parallel: u32,
    pub alone: usize,
    /// the parts' oids in the order of the range table, if they are not in
    /// it (for EXPLAIN)
    pub places: Vec<u32>,
}

/// Gather and GatherMerge: workers run the plan, and the leader takes their
/// rows, and runs it too
#[derive(Debug, Clone, PartialEq)]
pub struct Gather {
    pub input: Plan,
    pub workers: u32,
    /// GatherMerge: the order of the rows of each, which the result has, too
    pub merge: Option<Vec<SortKey>>,
    /// only one worker runs it, and the leader does not
    pub single: bool,
}

/// The tables of a partitionwise join
#[derive(Debug, Clone, PartialEq)]
pub struct Joined {
    /// the arms of a UNION
    pub set: bool,
    /// the tables that the query names, and how many rows were expected in
    /// each, before and after its conditions
    pub tables: Vec<(std::sync::Arc<Rel>, f64, f64)>,
    /// the columns of the rows: of which table, and which one there
    pub columns: Vec<(usize, usize)>,
    /// the order of the scans in the parts (planner::scans()) by their
    /// place in the range table
    pub order: Vec<usize>,
    /// not joins of the partitions, but the groups of each
    pub groups: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AppendPart {
    /// its rows in its own columns, and the ctid if it is needed
    pub plan: Plan,
    pub oid: u32,
    /// where the columns are (None: in the same places)
    pub map: Option<Vec<usize>>,
    /// Tag::Key: the columns of its primary key, or those of the ctid
    pub key: Vec<usize>,
}

/// PartitionPruneInfo: one partitioned table
#[derive(Debug, Clone, PartialEq)]
pub struct PruneStep {
    pub desc: std::sync::Arc<crate::partition::PartDesc>,
    /// conditions on its rows
    pub quals: Vec<BExpr>,
    /// where the columns of the table the query names are in it
    pub map: Option<Vec<usize>>,
    /// the parts of the Append below each partition, by their oids
    pub below: Vec<Vec<u32>>,
}

/// PlanRowMark: a table whose rows are locked
#[derive(Debug, Clone, PartialEq)]
pub struct RowMark {
    /// `oid` 0: one of an Append, whose rows have the oid and the key as the
    /// columns `key`
    /// the table, as the plan's scan names it
    pub table: String,
    pub oid: u32,
    /// where the row's key is, in the input's rows
    pub key: Vec<usize>,
    /// the columns of the table's unique keys
    pub unique: Vec<usize>,
    pub strength: crate::storage::LockStrength,
    pub wait: crate::ast::WaitPolicy,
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
    /// without either: the column after the prefix is not NULL
    pub not_null: bool,
    /// which values of the prefix are IS NULL (a bit for each)
    pub nulls: u32,
    /// what the entries in this range have to match, too
    pub checks: Vec<CheckExpr>,
    /// what a GiST index is searched for
    pub search: Vec<crate::gist::SearchExpr>,
}

impl KeyRangeExpr {
    pub fn exprs(&self) -> impl Iterator<Item = &BExpr> {
        self.prefix.iter().chain(self.lower.iter().chain(&self.upper).map(|b| &b.0)).chain(self.search.iter().map(|s| &s.value)).chain(self.checks.iter().flat_map(|c| &c.values))
    }

    pub fn map(&self, e: &dyn Fn(&BExpr) -> BExpr) -> KeyRangeExpr {
        let es = |v: &[BExpr]| v.iter().map(e).collect::<Vec<BExpr>>();
        let bound = |b: &Option<(BExpr, bool)>| b.as_ref().map(|(x, i)| (e(x), *i));
        KeyRangeExpr {
            prefix: es(&self.prefix),
            lower: bound(&self.lower),
            upper: bound(&self.upper),
            not_null: self.not_null,
            nulls: self.nulls,
            checks: self.checks.iter().map(|c| CheckExpr { values: es(&c.values), ..c.clone() }).collect(),
            search: self.search.iter().map(|s| crate::gist::SearchExpr { value: e(&s.value), ..s.clone() }).collect(),
        }
    }
}

/// A bitmap heap scan: the rows that `root` finds, in the table's order
#[derive(Debug, Clone, PartialEq)]
pub struct BitmapTree {
    pub root: Bitmap,
    /// what is true of these rows (bitmapqualorig)
    pub recheck: Vec<BExpr>,
    /// how many pages the indexes have
    pub pages: f64,
}

/// BitmapIndexScan, BitmapAnd and BitmapOr
#[derive(Debug, Clone, PartialEq)]
pub enum Bitmap {
    Index(BitmapIndex),
    /// `cost`, `share`: what it is expected to cost, and to find of the
    /// table (cost_bitmap_tree_node())
    And { parts: Vec<Bitmap>, cost: f64, share: f64 },
    Or { parts: Vec<Bitmap>, cost: f64, share: f64 },
}

#[derive(Debug, Clone, PartialEq)]
pub struct BitmapIndex {
    pub index: String,
    pub ranges: Vec<KeyRangeExpr>,
    /// the conditions that the ranges are made of
    pub conds: Vec<BExpr>,
    /// those of them that it only checks in part (LIKE)
    pub lossy: Vec<BExpr>,
    /// what the predicate of the index says besides
    pub pred: Vec<BExpr>,
    pub cost: f64,
    /// with what it takes to put the entries into the bitmap
    pub whole: f64,
    pub share: f64,
}

impl Bitmap {
    /// (cost, share)
    pub fn cost(&self) -> (f64, f64) {
        match self {
            Bitmap::Index(i) => (i.whole, i.share),
            Bitmap::And { cost, share, .. } | Bitmap::Or { cost, share, .. } => (*cost, *share),
        }
    }

    pub fn indexes<'b>(&'b self, f: &mut dyn FnMut(&'b BitmapIndex)) {
        match self {
            Bitmap::Index(i) => f(i),
            Bitmap::And { parts, .. } | Bitmap::Or { parts, .. } => parts.iter().for_each(|p| p.indexes(f)),
        }
    }

    /// The conditions that all rows are checked for, though indexes checked
    /// them in part
    pub fn lossy(&self) -> Vec<&BExpr> {
        match self {
            Bitmap::Index(i) => i.lossy.iter().collect(),
            Bitmap::And { parts, .. } => parts.iter().flat_map(|p| p.lossy()).collect(),
            Bitmap::Or { .. } => vec![],
        }
    }

    fn map(&self, e: &dyn Fn(&BExpr) -> BExpr) -> Bitmap {
        let all = |v: &[Bitmap]| v.iter().map(|p| p.map(e)).collect();
        match self {
            Bitmap::Index(i) => Bitmap::Index(BitmapIndex { ranges: i.ranges.iter().map(|r| r.map(e)).collect(), conds: i.conds.iter().map(e).collect(), pred: i.pred.iter().map(e).collect(), lossy: i.lossy.iter().map(e).collect(), ..i.clone() }),
            Bitmap::And { parts, cost, share } => Bitmap::And { parts: all(parts), cost: *cost, share: *share },
            Bitmap::Or { parts, cost, share } => Bitmap::Or { parts: all(parts), cost: *cost, share: *share },
        }
    }
}

impl BitmapTree {
    pub fn exprs(&self) -> Vec<&BExpr> {
        let mut v = Vec::new();
        self.root.indexes(&mut |i| v.extend(i.ranges.iter().flat_map(|r| r.exprs())));
        v
    }

    pub fn map(&self, e: &dyn Fn(&BExpr) -> BExpr) -> BitmapTree {
        BitmapTree { root: self.root.map(e), recheck: self.recheck.iter().map(e).collect(), pages: self.pages }
    }
}

/// A condition on a column of an index that does not say where to start:
/// it is `test` of one of the values
#[derive(Debug, Clone, PartialEq)]
pub struct CheckExpr {
    pub column: usize,
    pub test: crate::storage::codec::Test,
    pub values: Vec<BExpr>,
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
    /// where it is not the type's
    pub collation: crate::collate::State,
}

impl BExpr {
    /// Rebuild the expression bottom-up; `f` may replace a node (it sees each
    /// node before its children; returning Some stops the descent there).
    /// Subquery plans are not entered.
    /// A call that gives a set of rows. (json_populate_record() and
    /// json_to_record() are run the same way, and give one.)
    pub fn returns_set(&self) -> bool {
        matches!(self, BExpr::SrfCall { func, .. } if !matches!(func, crate::syscat::Srf::Json(crate::adt::json::JsonSrf::Record { set: false, .. })))
    }

    /// Look at it and all in it. (Without a copy of its constants, which can
    /// be large)
    pub fn visit(&self, f: &mut dyn FnMut(&BExpr)) {
        self.transform(&mut |x| {
            f(x);
            matches!(x, BExpr::Const(_)).then_some(BExpr::WindowRef(0))
        });
    }

    pub fn transform(&self, f: &mut dyn FnMut(&BExpr) -> Option<BExpr>) -> BExpr {
        if let Some(r) = f(self) {
            return r;
        }
        let mut t = |x: &BExpr| Box::new(x.transform(f));
        match self {
            BExpr::TableOid | BExpr::Ctid | BExpr::Const(_) | BExpr::Column(_) | BExpr::OuterColumn { .. } | BExpr::Param(_) | BExpr::WindowRef(_) | BExpr::SubValue(_) => self.clone(),
            BExpr::Arith { op, ty, left, right } => BExpr::Arith { op: *op, ty: ty.clone(), left: t(left), right: t(right) },
            BExpr::Grouping { set, masks, args } => BExpr::Grouping { set: t(set), masks: masks.clone(), args: args.iter().map(|x| x.transform(f)).collect() },
            BExpr::Collated { expr, ctype, what } => BExpr::Collated { expr: t(expr), ctype: *ctype, what },
            BExpr::Neg { ty, expr } => BExpr::Neg { ty: ty.clone(), expr: t(expr) },
            BExpr::Cmp { op, left, right } => BExpr::Cmp { op: *op, left: t(left), right: t(right) },
            BExpr::Concat(a, b) => BExpr::Concat(t(a), t(b)),
            BExpr::And(a, b) => BExpr::And(t(a), t(b)),
            BExpr::Or(a, b) => BExpr::Or(t(a), t(b)),
            BExpr::Not(a) => BExpr::Not(t(a)),
            BExpr::IsNull { expr, negated } => BExpr::IsNull { expr: t(expr), negated: *negated },
            BExpr::IsBool { expr, value, negated } => BExpr::IsBool { expr: t(expr), value: *value, negated: *negated },
            BExpr::IsDistinct { left, right, negated } => BExpr::IsDistinct { left: t(left), right: t(right), negated: *negated },
            BExpr::InList { expr, list, negated } => {
                let e2 = t(expr);
                BExpr::InList { expr: e2, list: list.iter().map(|x| x.transform(f)).collect(), negated: *negated }
            }
            BExpr::Like { expr, pattern, case_insensitive, negated } => {
                BExpr::Like { expr: t(expr), pattern: t(pattern), case_insensitive: *case_insensitive, negated: *negated }
            }
            BExpr::Case { whens, else_expr } => BExpr::Case {
                whens: whens.iter().map(|(a, b)| (a.transform(f), b.transform(f))).collect(),
                else_expr: else_expr.as_ref().map(|x| Box::new(x.transform(f))),
            },
            BExpr::Secure { level, expr } => BExpr::Secure { level: *level, expr: t(expr) },
            BExpr::Domain { expr, checks } => BExpr::Domain { expr: t(expr), checks: checks.clone() },
            BExpr::Cast { expr, from, to, explicit } => BExpr::Cast { expr: t(expr), from: from.clone(), to: to.clone(), explicit: *explicit },
            BExpr::Context { expr, context } => BExpr::Context { expr: t(expr), context: context.clone() },
            BExpr::Func { func, args, ty } => BExpr::Func { func: *func, args: args.iter().map(|x| x.transform(f)).collect(), ty: ty.clone() },
            BExpr::UserFn { call, args } => BExpr::UserFn { call: call.clone(), args: args.iter().map(|x| x.transform(f)).collect() },
            BExpr::Cat { func, args, ty } => BExpr::Cat { func: *func, args: args.iter().map(|x| x.transform(f)).collect(), ty: ty.clone() },
            BExpr::SrfCall { func, args } => BExpr::SrfCall { func: *func, args: args.iter().map(|x| x.transform(f)).collect() },
            BExpr::ArrayCons { items, elem } => BExpr::ArrayCons { items: items.iter().map(|x| x.transform(f)).collect(), elem: elem.clone() },
            BExpr::Row(items, info) => BExpr::Row(items.iter().map(|x| x.transform(f)).collect(), info.clone()),
            BExpr::SqlJson { op, args, ty } => BExpr::SqlJson { op: op.clone(), args: args.iter().map(|x| x.transform(f)).collect(), ty: ty.clone() },
            BExpr::JsonConv { conv, args, ty } => BExpr::JsonConv { conv: *conv, args: args.iter().map(|x| x.transform(f)).collect(), ty: ty.clone() },
            BExpr::RowCompare { eqs, ops, or_equal } => BExpr::RowCompare {
                eqs: eqs.iter().map(|x| x.transform(f)).collect(),
                ops: ops.iter().map(|x| x.transform(f)).collect(),
                or_equal: *or_equal,
            },
            BExpr::Field { expr, index } => BExpr::Field { expr: t(expr), index: *index },
            BExpr::FieldStore { expr, index, value, typ } => BExpr::FieldStore { expr: t(expr), index: *index, value: t(value), typ: *typ },
            BExpr::ElementStore { expr, index, value, elem_oid } => BExpr::ElementStore { expr: t(expr), index: t(index), value: t(value), elem_oid: *elem_oid },
            BExpr::RowIsNull { expr, not } => BExpr::RowIsNull { expr: t(expr), not: *not },
            BExpr::Subscript { expr, index } => BExpr::Subscript { expr: t(expr), index: t(index) },
            BExpr::ScalarArrayOp { op, left, right, all } => BExpr::ScalarArrayOp { op: *op, left: t(left), right: t(right), all: *all },
            BExpr::ArrayTest { left, right, test, all } => BExpr::ArrayTest { left: t(left), right: t(right), test: test.clone(), all: *all },
            BExpr::Regex { expr, pattern, case_insensitive, negated } => {
                BExpr::Regex { expr: t(expr), pattern: t(pattern), case_insensitive: *case_insensitive, negated: *negated }
            }
            BExpr::SubLink { kind, plan, test, negated } => BExpr::SubLink {
                kind: kind.clone(),
                plan: plan.clone(),
                test: test.as_ref().map(|x| Box::new(x.transform(f))),
                negated: *negated,
            },
        }
    }

    /// Current-row columns the expression reads; None if it contains a
    /// correlated subquery (which may read any of them).
    pub fn columns_used(&self) -> Option<Vec<usize>> {
        let mut cols = Vec::new();
        let mut sub = false;
        self.transform(&mut |e| {
            match e {
                BExpr::Column(i) => cols.push(*i),
                BExpr::SubLink { plan, .. } => sub |= crate::analyze::is_correlated(plan),
                _ => {}
            }
            None
        });
        if sub { None } else { Some(cols) }
    }

    /// The condition itself, whatever its security level
    pub fn bare(&self) -> &BExpr {
        match self {
            BExpr::Secure { expr, .. } => expr,
            e => e,
        }
    }

    /// Renumber current-row columns.
    pub fn map_columns(&self, m: &dyn Fn(usize) -> usize) -> BExpr {
        if self.columns_used().is_none() {
            return crate::rewrite::move_columns(self, m);
        }
        self.transform(&mut |e| match e {
            BExpr::Column(i) => Some(BExpr::Column(m(*i))),
            _ => None,
        })
    }
}
