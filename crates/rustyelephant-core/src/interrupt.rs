//! Query cancellation (CHECK_FOR_INTERRUPTS() of miscadmin.h). Each session
//! has a flag that another thread can set: the server does when a cancel
//! request arrives or the client goes away. The statement notices it at the
//! next check and fails with 57014.

use crate::error::{PgError, PgResult};
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

/// How many sessions' flags are set and threads are over their memory limit
/// (InterruptPending, but for the whole
/// process): checks run for every expression, and this keeps them to one load.
static PENDING: AtomicUsize = AtomicUsize::new(0);

#[derive(Debug, Clone, Default)]
pub struct Interrupt(Arc<State>);

#[derive(Debug, Default)]
struct State {
    pending: AtomicBool,
    /// it is the statement's timeout that cancels it
    timeout: AtomicBool,
    /// which statement's timer counts, if one is set (odd)
    timer: AtomicU64,
}

impl Interrupt {
    /// Cancel the statement the session is running.
    pub fn cancel(&self) {
        if !self.0.pending.swap(true, Ordering::SeqCst) {
            pend();
        }
    }

    /// Forget a cancellation that came while no statement ran. Called when a
    /// new one arrives, before it starts.
    pub fn clear(&self) {
        if self.0.pending.swap(false, Ordering::SeqCst) {
            unpend();
        }
    }

    /// statement_timeout: cancel the statement if it still runs after this
    /// many milliseconds. None: no timeout, or one is set already
    pub fn time_out_after(&self, ms: u64) -> Option<Timer> {
        if ms == 0 || self.0.timer.load(Ordering::SeqCst) % 2 == 1 {
            return None;
        }
        let id = self.0.timer.fetch_add(1, Ordering::SeqCst) + 1;
        let _ = timers().send((Instant::now() + Duration::from_millis(ms), id, self.clone()));
        Some(Timer(self.clone()))
    }

    /// Make this the flag that checks on the current thread look at.
    pub fn enter(&self) {
        CURRENT.with(|c| *c.borrow_mut() = self.clone());
    }
}

/// A statement's timeout: dropping it is the end of the statement
pub struct Timer(Interrupt);

impl Drop for Timer {
    fn drop(&mut self) {
        self.0.0.timer.fetch_add(1, Ordering::SeqCst);
        // it came too late
        if self.0.0.timeout.swap(false, Ordering::SeqCst) {
            self.0.clear();
        }
    }
}

type Alarm = (Instant, u64, Interrupt);

/// The thread that waits for all sessions' timeouts
fn timers() -> &'static Sender<Alarm> {
    static TIMERS: OnceLock<Sender<Alarm>> = OnceLock::new();
    TIMERS.get_or_init(|| {
        let (tx, rx) = channel::<Alarm>();
        std::thread::spawn(move || {
            let mut set: Vec<Alarm> = Vec::new();
            loop {
                let next = set.iter().map(|a| a.0).min();
                let got = match next {
                    None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
                    Some(t) => rx.recv_timeout(t.saturating_duration_since(Instant::now())),
                };
                match got {
                    Ok(a) => set.push(a),
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => return,
                }
                let now = Instant::now();
                set.retain(|(at, id, i)| {
                    let current = i.0.timer.load(Ordering::SeqCst) == *id;
                    if current && *at <= now {
                        i.0.timeout.store(true, Ordering::SeqCst);
                        i.cancel();
                    }
                    current && *at > now
                });
            }
        });
        tx
    })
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
    crate::memory::check_limits(locked, || CURRENT.with(|c| c.borrow().0.pending.load(Ordering::Relaxed)))?;
    CURRENT.with(|c| {
        let c = c.borrow();
        if c.0.pending.load(Ordering::Relaxed) {
            c.clear();
            if c.0.timeout.swap(false, Ordering::SeqCst) {
                return Err(PgError::new("57014", "canceling statement due to statement timeout"));
            }
            return Err(PgError::new("57014", "canceling statement due to user request"));
        }
        Ok(())
    })
}
