//! PL/pgSQL (src/pl/plpgsql): its grammar, and the interpreter of the
//! trees it makes.

pub mod errcodes;
pub mod exec;
pub mod gram;

pub use exec::{call, run_inline, validate};
