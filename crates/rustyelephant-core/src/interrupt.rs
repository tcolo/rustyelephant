//! Query cancellation (CHECK_FOR_INTERRUPTS() of miscadmin.h). Each session
//! has a flag that another thread can set: the server does when a cancel
//! request arrives or the client goes away. The statement notices it at the
//! next check and fails with 57014.

use crate::error::{PgError, PgResult};
use std::cell::RefCell;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// How many sessions' flags are set and threads are over their memory limit
/// (InterruptPending, but for the whole
/// process): checks run for every expression, and this keeps them to one load.
static PENDING: AtomicUsize = AtomicUsize::new(0);

#[derive(Debug, Clone, Default)]
pub struct Interrupt(Arc<AtomicBool>);

impl Interrupt {
    /// Cancel the statement the session is running.
    pub fn cancel(&self) {
        if !self.0.swap(true, Ordering::SeqCst) {
            pend();
        }
    }

    /// Forget a cancellation that came while no statement ran. Called when a
    /// new one arrives, before it starts.
    pub fn clear(&self) {
        if self.0.swap(false, Ordering::SeqCst) {
            unpend();
        }
    }

    /// Make this the flag that checks on the current thread look at.
    pub fn enter(&self) {
        CURRENT.with(|c| *c.borrow_mut() = self.clone());
    }
}

thread_local! {
    static CURRENT: RefCell<Interrupt> = RefCell::new(Interrupt::default());
}

/// Something waits for the next check on some thread
pub(crate) fn pend() {
    PENDING.fetch_add(1, Ordering::SeqCst);
}

pub(crate) fn unpend() {
    PENDING.fetch_sub(1, Ordering::SeqCst);
}

/// Fail if the running statement was cancelled. The flag is reset, so that
/// cleaning up after the error is not interrupted again. Memory limits are
/// reported here too.
#[inline(always)]
pub fn check_for_interrupts() -> PgResult<()> {
    if PENDING.load(Ordering::Relaxed) == 0 { Ok(()) } else { process_interrupts(false) }
}

/// The same where a lock is held that other sessions need: this returns at
/// once, while the other one may pause a large statement
#[inline(always)]
pub fn check_for_interrupts_locked() -> PgResult<()> {
    if PENDING.load(Ordering::Relaxed) == 0 { Ok(()) } else { process_interrupts(true) }
}

#[cold]
#[inline(never)]
fn process_interrupts(locked: bool) -> PgResult<()> {
    crate::memory::check_limits(locked, || CURRENT.with(|c| c.borrow().0.load(Ordering::Relaxed)))?;
    CURRENT.with(|c| {
        let c = c.borrow();
        if c.0.load(Ordering::Relaxed) {
            c.clear();
            return Err(PgError::new("57014", "canceling statement due to user request"));
        }
        Ok(())
    })
}
