//! rustyelephant-core: a Rust port of the PostgreSQL query engine.
//!
//! Pipeline, mirroring PostgreSQL's backend:
//!   scan (scan.l) -> parser (gram.y) -> analyze (parser/analyze.c + a
//!   minimal planner) -> exec (executor/) over catalog (in-memory heap).

pub mod adt;
pub mod acl;
pub mod aclcat;
pub mod analyze;
pub mod roles;
pub mod scram;
pub mod guc_names;
pub mod datetime;
pub mod diamond;
pub mod domains;
pub mod datetime_ops;
pub mod ast;
pub mod catalog;
pub mod conflict;
pub mod copy;
pub mod costsize;
pub mod engine;
pub mod error;
pub mod exec;
pub mod explain;
pub mod family;
pub mod generated;
pub mod grouping;
pub mod fmgr;
pub mod funcs;
pub mod functions;
pub mod scan;
pub mod schema;
pub mod selfuncs;
pub mod sequence;
pub mod indexing;
pub mod inherit;
pub mod like;
pub mod lookup_expand;
pub mod interrupt;
pub mod memory;
pub mod names;
pub mod resolve;
pub mod merge;
pub mod node_agg;
pub mod node_window;
pub mod nodes;
pub mod numeric;
pub mod optimizer;
pub mod parse_cte;
pub mod partition;
pub mod partprune;
pub mod parse_expr;
pub mod parser;
pub mod stack;
pub mod statistics;
pub mod storage;
pub mod syscat;
pub mod trigger;
pub mod pgcat;
pub mod pgtype;
pub mod typecmds;
pub mod plan;
pub mod plpgsql;
pub mod policy;
pub mod predtest;
pub mod reloptions;
pub mod rewrite;
pub mod ri;
pub mod ruleutils;
pub mod types;
pub mod vector;
pub mod viewdef;
pub mod views;

pub use engine::{CopyIo, Database, ExecResult, Session, TxnEvent, TxnStatus};
pub use error::{PgError, PgResult};
pub use types::{DataType, Datum};
