//! Error reporting, modeled on PostgreSQL's `ereport` + SQLSTATE codes
//! (src/backend/utils/errcodes.txt). Instead of longjmp we return `Result`.

use std::fmt;

#[derive(Debug, Clone, PartialEq)]
pub struct PgError {
    pub sqlstate: &'static str,
    pub message: String,
    /// errdetail()
    pub detail: Option<String>,
    /// errhint()
    pub hint: Option<String>,
    /// error cursor position (1-based, in characters), like errposition()
    pub position: Option<usize>,
    /// errcontext() lines, innermost first
    pub context: Option<String>,
    /// what few errors have
    pub extra: Option<Box<ErrorExtra>>,
}

/// The rarer fields of an ErrorData
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ErrorExtra {
    /// the row that the detail shows, and its table
    pub row: Option<(u32, Vec<crate::types::Datum>)>,
    /// internalerrquery(): `position` is one in this text, not in the
    /// client's query
    pub query: Option<String>,
    /// raised by the user's code: never a reason to run a statement again
    pub raised: bool,
    /// the context has all callers already
    pub complete: bool,
    /// errtable() and the like: schema, table, column, data type, constraint
    pub names: [Option<String>; 5],
    /// the messages sent before the error
    pub notices: Vec<(&'static str, String)>,
}

/// The code of a condition that is not one of the engine's own
pub fn intern_sqlstate(s: &str) -> &'static str {
    static CODES: std::sync::Mutex<std::collections::BTreeSet<&'static str>> = std::sync::Mutex::new(std::collections::BTreeSet::new());
    let mut codes = CODES.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(c) = codes.get(s) {
        return c;
    }
    let c: &'static str = Box::leak(s.to_string().into_boxed_str());
    codes.insert(c);
    c
}

/// A notice with all its parts, as ExecResult::notices has it
pub fn notice_text(message: &str, detail: Option<&str>, hint: Option<&str>, sqlstate: &str, context: Option<&str>) -> String {
    format!("{message}\u{1}{}\u{1}{}\u{1}{sqlstate}\u{1}{}", detail.unwrap_or(""), hint.unwrap_or(""), context.unwrap_or(""))
}

pub type PgResult<T> = Result<T, PgError>;

impl PgError {
    pub fn new(sqlstate: &'static str, message: impl Into<String>) -> Self {
        PgError { sqlstate, message: crate::names::clean(message.into()), detail: None, hint: None, position: None, context: None, extra: None }
    }

    pub fn with_detail(mut self, d: impl Into<String>) -> Self {
        self.detail = Some(crate::names::clean(d.into()));
        self
    }

    pub fn with_position(mut self, p: usize) -> Self {
        self.position = Some(p);
        self
    }

    /// add an outer errcontext() line
    pub fn with_context(mut self, c: impl Into<String>) -> Self {
        if self.extra.as_ref().is_some_and(|x| x.complete) {
            return self;
        }
        let c = crate::names::clean(c.into());
        self.context = Some(match self.context.take() {
            Some(inner) => format!("{inner}\n{c}"),
            None => c,
        });
        self
    }

    pub fn with_state(mut self, sqlstate: &'static str) -> Self {
        self.sqlstate = sqlstate;
        self
    }

    /// errtableconstraint()
    pub fn with_constraint(mut self, table: &str, constraint: &str) -> Self {
        self.extra().names = [Some(crate::names::schema_of(table).into()), Some(crate::names::bare(table).into()), None, None, Some(constraint.into())];
        self
    }

    /// ExecBuildSlotValueDescription(), for those who may see all of it
    pub fn with_row(mut self, table: u32, row: &[crate::types::Datum]) -> PgError {
        self.extra().row = Some((table, row.to_vec()));
        self.with_detail(format!("Failing row contains ({}).", crate::engine::format_failing(row)))
    }
    pub fn extra(&mut self) -> &mut ErrorExtra {
        self.extra.get_or_insert_with(Default::default)
    }

    /// internalerrquery(): the position is one in this query
    pub fn with_query(mut self, q: impl Into<String>) -> Self {
        self.extra().query = Some(q.into());
        self
    }

    pub fn internal_query(&self) -> Option<&str> {
        self.extra.as_ref()?.query.as_deref()
    }

    pub fn is_raised(&self) -> bool {
        self.extra.as_ref().is_some_and(|x| x.raised)
    }

    pub fn with_hint(mut self, h: impl Into<String>) -> Self {
        self.hint = Some(crate::names::clean(h.into()));
        self
    }
}

impl fmt::Display for PgError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ERROR:  {} (SQLSTATE {})", self.message, self.sqlstate)
    }
}

impl std::error::Error for PgError {}

/// SQLSTATE codes used by the engine (subset of errcodes.txt).
pub mod code {
    pub const SYNTAX_ERROR: &str = "42601";
    pub const UNDEFINED_TABLE: &str = "42P01";
    pub const UNDEFINED_COLUMN: &str = "42703";
    pub const AMBIGUOUS_COLUMN: &str = "42702";
    pub const DUPLICATE_TABLE: &str = "42P07";
    pub const DUPLICATE_COLUMN: &str = "42701";
    pub const UNDEFINED_FUNCTION: &str = "42883";
    pub const UNDEFINED_OBJECT: &str = "42704";
    pub const DATATYPE_MISMATCH: &str = "42804";
    pub const GROUPING_ERROR: &str = "42803";
    pub const UNIQUE_VIOLATION: &str = "23505";
    pub const CHECK_VIOLATION: &str = "23514";
    pub const FOREIGN_KEY_VIOLATION: &str = "23503";
    pub const INVALID_FOREIGN_KEY: &str = "42830";
    pub const NOT_NULL_VIOLATION: &str = "23502";
    pub const DIVISION_BY_ZERO: &str = "22012";
    pub const NUMERIC_VALUE_OUT_OF_RANGE: &str = "22003";
    pub const DATETIME_VALUE_OUT_OF_RANGE: &str = "22008";
    pub const INVALID_TEXT_REPRESENTATION: &str = "22P02";
    pub const STRING_DATA_RIGHT_TRUNCATION: &str = "22001";
    pub const CARDINALITY_VIOLATION: &str = "21000";
    pub const FEATURE_NOT_SUPPORTED: &str = "0A000";
    pub const IN_FAILED_SQL_TRANSACTION: &str = "25P02";
    pub const ACTIVE_SQL_TRANSACTION: &str = "25001";
    pub const NO_ACTIVE_SQL_TRANSACTION: &str = "25P01";
    pub const UNDEFINED_PARAMETER: &str = "42P02";
    pub const INVALID_PARAMETER_VALUE: &str = "22023";
    pub const SERIALIZATION_FAILURE: &str = "40001";
    pub const INVALID_ROW_COUNT: &str = "2201W";
    pub const AMBIGUOUS_FUNCTION: &str = "42725";
    pub const INVALID_COLUMN_REFERENCE: &str = "42P10";
    pub const INVALID_RECURSION: &str = "42P19";
    pub const STRING_DATA_LENGTH_MISMATCH: &str = "22026";
    pub const ARRAY_SUBSCRIPT_ERROR: &str = "2202E";
    pub const UNDEFINED_SCHEMA: &str = "3F000";
    pub const INTERNAL_ERROR: &str = "XX000";
    pub const DUPLICATE_OBJECT: &str = "42710";
    pub const CANNOT_COERCE: &str = "42846";
    pub const INVALID_SAVEPOINT_SPECIFICATION: &str = "3B001";
    pub const INVALID_REGULAR_EXPRESSION: &str = "2201B";
    pub const INVALID_ESCAPE_SEQUENCE: &str = "22025";
    pub const INVALID_USE_OF_ESCAPE_CHARACTER: &str = "2200C";
    pub const NULL_VALUE_NOT_ALLOWED: &str = "22004";
    pub const PROGRAM_LIMIT_EXCEEDED: &str = "54000";
    pub const SUBSTRING_ERROR: &str = "22011";
    pub const INVALID_NAME: &str = "42602";
    pub const CHARACTER_NOT_IN_REPERTOIRE: &str = "22021";
    pub const UNTRANSLATABLE_CHARACTER: &str = "22P05";
    pub const INDETERMINATE_DATATYPE: &str = "42P18";
    pub const WRONG_OBJECT_TYPE: &str = "42809";
    pub const INSUFFICIENT_PRIVILEGE: &str = "42501";
    pub const SEQUENCE_GENERATOR_LIMIT_EXCEEDED: &str = "2200H";
    pub const OBJECT_NOT_IN_PREREQUISITE_STATE: &str = "55000";
    pub const DEPENDENT_OBJECTS_STILL_EXIST: &str = "2BP01";
    pub const GENERATED_ALWAYS: &str = "428C9";
    pub const INVALID_TABLE_DEFINITION: &str = "42P16";
    pub const RESERVED_NAME: &str = "42939";
    pub const INVALID_GRANT_OPERATION: &str = "0LP01";
    pub const OBJECT_IN_USE: &str = "55006";
}

#[macro_export]
macro_rules! pg_err {
    ($code:expr, $($arg:tt)*) => {
        Err($crate::error::PgError::new($code, format!($($arg)*)))
    };
}
