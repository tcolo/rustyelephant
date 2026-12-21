//! rustyelephant-core: a Rust port of the PostgreSQL query engine.
//!
//! Pipeline, mirroring PostgreSQL's backend:
//!   lexer (scan.l) -> parser (gram.y) -> analyze (parser/analyze.c + a
//!   minimal planner) -> exec (executor/) over catalog (in-memory heap).

pub mod adt;
pub mod analyze;
pub mod datetime;
pub mod datetime_ops;
pub mod ast;
pub mod catalog;
pub mod engine;
pub mod error;
pub mod exec;
pub mod fmgr;
pub mod funcs;
pub mod lexer;
pub mod node_agg;
pub mod nodes;
pub mod numeric;
pub mod optimizer;
pub mod parse_expr;
pub mod parser;
pub mod storage;
pub mod syscat;
pub mod pgcat;
pub mod plan;
pub mod ruleutils;
pub mod types;

pub use engine::{Database, ExecResult, Session, TxnEvent, TxnStatus};
pub use error::{PgError, PgResult};
pub use types::{DataType, Datum};
