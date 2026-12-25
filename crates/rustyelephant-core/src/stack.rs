//! check_stack_depth() (utils/misc/stack_depth.c): recursive passes over a
//! statement stop with an error before the thread's stack runs out, since an
//! overflow would take the whole server down.
//!
//! Two limits work together. The parser counts how deep the tree it builds
//! is (`max_nesting`), which bounds the passes that cannot fail (cloning,
//! dropping, optimizing). The passes with large frames call
//! `check_stack_depth`, which looks at the stack actually used.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::error::{PgError, PgResult};
use std::cell::Cell;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The stack size to run sessions on; the memory is only touched, and so
/// used, by deeply nested statements.
pub const SESSION_STACK: usize = 256 << 20;

/// Stack allowed for one nesting level in the passes that don't check
const BYTES_PER_LEVEL: usize = 4096;

/// Stack that may be used, in bytes. The default suits 2 MB threads.
static LIMIT: AtomicUsize = AtomicUsize::new(1 << 20);

thread_local! {
    static BASE: Cell<usize> = const { Cell::new(0) };
}

#[inline(never)]
fn here() -> usize {
    let x = 0u8;
    std::hint::black_box(&x) as *const u8 as usize
}

/// Tell the checks how large the stacks of session threads are.
pub fn set_stack_size(bytes: usize) {
    LIMIT.store(bytes / 4 * 3, Ordering::Relaxed);
}

/// set_stack_base(): called where a thread starts to work on a statement.
pub fn set_stack_base() {
    BASE.with(|b| b.set(here()));
}

/// Nesting levels allowed in one statement's parse tree: about 49,000 on
/// a session's stack
pub fn max_nesting() -> usize {
    LIMIT.load(Ordering::Relaxed) / BYTES_PER_LEVEL
}

pub fn too_deep() -> PgError {
    PgError::new("54001", "stack depth limit exceeded")
}

pub fn check_stack_depth() -> PgResult<()> {
    let now = here();
    let base = BASE.with(|b| {
        // not set, or a shallower caller than the one that set it
        if b.get() < now {
            b.set(now);
        }
        b.get()
    });
    if base - now > LIMIT.load(Ordering::Relaxed) { Err(too_deep()) } else { Ok(()) }
}
