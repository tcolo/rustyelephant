//! Query cancellation (CHECK_FOR_INTERRUPTS() of miscadmin.h). Each session
//! has a flag that another thread can set: the server does when a cancel
//! request arrives or the client goes away. The statement notices it at the
//! next check and fails with 57014.

use crate::error::{PgError, PgResult};
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
#[cfg(not(target_family = "wasm"))]
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// How many sessions' flags are set and threads are over their memory limit
/// (InterruptPending, but for the whole
/// process): checks run for every expression, and this keeps them to one load.
static PENDING: AtomicUsize = AtomicUsize::new(0);

#[derive(Clone, Default)]
pub struct Interrupt(Arc<State>);

impl std::fmt::Debug for Interrupt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Interrupt({})", self.0.pending.load(Ordering::Relaxed))
    }
}

/// What tells a connection that waits for its client that the session is over
type Hook = Box<dyn Fn() + Send>;

/// The sessions by pid
static BACKENDS: LazyLock<Mutex<std::collections::BTreeMap<i32, (Interrupt, Arc<Activity>)>>> = LazyLock::new(Default::default);

/// What a session is doing (PgBackendStatus)
#[derive(Debug, Default)]
pub struct Activity {
    pub pid: i32,
    /// who logged in
    pub role: u32,
    pub start: i64,
    pub address: Option<std::net::SocketAddr>,
    /// backend_type
    pub kind: &'static str,
    /// its number, which is also that of its temporary schema
    pub number: std::sync::OnceLock<i32>,
    state: Mutex<Doing>,
}

#[derive(Debug, Default, Clone)]
pub struct Doing {
    pub state: &'static str,
    pub query: String,
    pub application: String,
    pub query_start: i64,
    pub state_change: i64,
    /// 0: there is no transaction
    pub xact_start: i64,
    /// the transaction's number, once it has changed something
    pub xid: Option<u64>,
    /// wait_event_type and wait_event
    pub wait: Option<(&'static str, &'static str)>,
}

impl Activity {
    pub fn new(pid: i32, role: u32, address: Option<std::net::SocketAddr>) -> Activity {
        let now = crate::datetime::now_usecs();
        Activity { pid, role, start: now, address, kind: "client backend", number: Default::default(), state: Mutex::new(Doing { state: "idle", state_change: now, ..Doing::default() }) }
    }

    /// A process of the server's own: it has no role
    pub fn background(pid: i32, kind: &'static str) -> Activity {
        Activity { kind, ..Activity::new(pid, 0, None) }
    }

    pub fn in_database(&self) -> bool {
        self.kind != "autovacuum launcher"
    }

    pub fn state(&self) -> Doing {
        lock(&self.state).clone()
    }

    pub fn change(&self, f: impl FnOnce(&mut Doing)) {
        f(&mut lock(&self.state));
    }

    /// pgstat_report_activity(): how long the last state lasted, in
    /// microseconds, and which it was
    pub fn report(&self, state: &'static str, query: Option<&str>) -> (&'static str, i64) {
        let now = crate::datetime::now_usecs();
        let mut s = lock(&self.state);
        if let Some(q) = query {
            // track_activity_query_size
            let mut end = q.len().min(1023);
            while !q.is_char_boundary(end) {
                end -= 1;
            }
            s.query.clear();
            s.query.push_str(&q[..end]);
            s.query_start = now;
        }
        let was = (s.state, now - s.state_change);
        s.state = state;
        s.state_change = now;
        was
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// A session's entry among the backends, until it is dropped
pub struct Backend(i32);

impl Backend {
    pub fn register(i: &Interrupt, a: Arc<Activity>) -> Backend {
        let pid = a.pid;
        let _ = i.0.activity.set(a.clone());
        lock(&BACKENDS).insert(pid, (i.clone(), a));
        // (it came while the server is shutting down)
        if shutting_down() {
            i.terminate();
        }
        Backend(pid)
    }
}

impl Drop for Backend {
    fn drop(&mut self) {
        lock(&BACKENDS).remove(&self.0);
    }
}

static SHUTDOWN: AtomicBool = AtomicBool::new(false);

/// Is the server about to end?
pub fn shutting_down() -> bool {
    SHUTDOWN.load(Ordering::SeqCst)
}

/// A fast shutdown (process_pm_shutdown_request()): every session is
/// terminated. false: some have not ended in this time
pub fn shut_down(patience: Duration) -> bool {
    SHUTDOWN.store(true, Ordering::SeqCst);
    let all: Vec<Interrupt> = lock(&BACKENDS).values().map(|b| b.0.clone()).collect();
    all.iter().for_each(Interrupt::terminate);
    let end = Instant::now() + patience;
    while !lock(&BACKENDS).is_empty() {
        if Instant::now() > end {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    true
}

/// A process that can be told to stop, and its role (0: one of the
/// server's own)
pub fn backend(pid: i32) -> Option<(Interrupt, u32)> {
    lock(&BACKENDS).get(&pid).map(|b| (b.0.clone(), b.1.role))
}

/// Is it an autovacuum worker?
pub fn is_worker(pid: i32) -> bool {
    lock(&BACKENDS).get(&pid).is_some_and(|b| b.1.kind == "autovacuum worker")
}

/// A session waits for this one: if that is only an automatic ANALYZE, it
/// is cancelled
pub fn give_way(pid: i32) {
    if let Some((i, _)) = lock(&BACKENDS).get(&pid).filter(|b| b.1.kind == "autovacuum worker") {
        i.cancel();
    }
}

/// A pid that no session has
pub fn free_pid() -> i32 {
    let b = lock(&BACKENDS);
    loop {
        let pid = i32::from_le_bytes(crate::scram::random::<4>()) & 0x7FFF_FFFF;
        if pid > 1 && !b.contains_key(&pid) {
            return pid;
        }
    }
}

/// pgstat_report_wait_start(): the running session waits for this until the
/// result is dropped
pub fn waits(class: &'static str, event: &'static str) -> Waiting {
    let a = CURRENT.with(|c| c.borrow().0.activity.get().cloned());
    if let Some(a) = &a {
        a.change(|s| s.wait = Some((class, event)));
    }
    Waiting(a)
}

pub struct Waiting(Option<Arc<Activity>>);

impl Drop for Waiting {
    fn drop(&mut self) {
        if let Some(a) = &self.0 {
            a.change(|s| s.wait = None);
        }
    }
}

pub fn backends() -> Vec<Arc<Activity>> {
    lock(&BACKENDS).values().map(|b| b.1.clone()).collect()
}

/// ProcDiePending of the running statement's session?
pub fn terminating() -> bool {
    CURRENT.with(|c| c.borrow().0.terminated.load(Ordering::SeqCst))
}

pub const TERMINATED: &str = "terminating connection due to administrator command";

#[derive(Default)]
struct State {
    pending: AtomicBool,
    /// pg_terminate_backend(): the session ends
    terminated: AtomicBool,
    hook: Mutex<Option<Hook>>,
    /// it is the statement's timeout that cancels it
    timeout: AtomicBool,
    /// what the others see of the session
    activity: OnceLock<Arc<Activity>>,
    /// which statement's timer counts, if one is set (odd)
    timer: AtomicU64,
    /// the same for the transaction's; 0: none
    transaction: AtomicU64,
    /// why the session ends, if nobody has asked for it
    reason: OnceLock<Reason>,
}

/// The SQLSTATE and the message of the FATAL error that ends a session
pub type Reason = (&'static str, &'static str);

pub const TRANSACTION_TIMEOUT: Reason = ("25P04", "terminating connection due to transaction timeout");
pub const IDLE_IN_TRANSACTION: Reason = ("25P03", "terminating connection due to idle-in-transaction timeout");
pub const IDLE_SESSION: Reason = ("57P05", "terminating connection due to idle-session timeout");

impl Interrupt {
    /// Whom to tell when the session is terminated
    pub fn on_termination(&self, f: impl Fn() + Send + 'static) {
        *lock(&self.0.hook) = Some(Box::new(f));
    }

    /// pg_terminate_backend(): the running statement fails, and the
    /// connection is closed
    pub fn terminate(&self) {
        self.0.terminated.store(true, Ordering::SeqCst);
        self.cancel();
        if let Some(f) = &*lock(&self.0.hook) {
            f();
        }
    }

    /// Why it was terminated
    pub fn reason(&self) -> Reason {
        self.0.reason.get().copied().unwrap_or(("57P01", TERMINATED))
    }

    pub fn is_terminated(&self) -> bool {
        self.0.terminated.load(Ordering::SeqCst)
    }

    /// Cancel the statement the session is running.
    pub fn cancel(&self) {
        if !self.0.pending.swap(true, Ordering::SeqCst) {
            pend();
        }
    }

    /// Forget a cancellation that came while no statement ran. Called when a
    /// new one arrives, before it starts.
    pub fn clear(&self) {
        if self.0.terminated.load(Ordering::SeqCst) {
            return;
        }
        self.reset();
    }

    /// The session is over
    pub fn reset(&self) {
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
        set_alarm((Instant::now() + Duration::from_millis(ms), id, self.clone(), Limit::Statement));
        Some(Timer(self.clone()))
    }

    /// transaction_timeout: the session ends if the transaction has not by
    /// then, whether it runs a statement or waits for the client
    pub fn transaction_ends_after(&self, ms: u64) -> Option<TransactionTimer> {
        static LAST: AtomicU64 = AtomicU64::new(0);
        if ms == 0 {
            return None;
        }
        let id = LAST.fetch_add(1, Ordering::SeqCst) + 1;
        self.0.transaction.store(id, Ordering::SeqCst);
        set_alarm((Instant::now() + Duration::from_millis(ms), id, self.clone(), Limit::Transaction));
        Some(TransactionTimer(self.clone(), id))
    }

    pub fn transaction_ends(&self) {
        self.0.transaction.store(0, Ordering::SeqCst);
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

/// Dropped with its transaction
pub struct TransactionTimer(Interrupt, u64);

impl Drop for TransactionTimer {
    fn drop(&mut self) {
        // (the next transaction may have its own already)
        let _ = self.0.0.transaction.compare_exchange(self.1, 0, Ordering::SeqCst, Ordering::SeqCst);
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Limit {
    Statement,
    Transaction,
}

type Alarm = (Instant, u64, Interrupt, Limit);

#[cfg(not(target_family = "wasm"))]
fn set_alarm(a: Alarm) {
    let _ = timers().send(a);
}

/// Without threads, the running statement looks at the clock itself: an
/// alarm is something pending until it is over
#[cfg(target_family = "wasm")]
fn set_alarm(a: Alarm) {
    ALARMS.with(|s| s.borrow_mut().push(a));
    pend();
}

#[cfg(target_family = "wasm")]
thread_local! {
    static ALARMS: RefCell<Vec<Alarm>> = const { RefCell::new(Vec::new()) };
}

#[cfg(target_family = "wasm")]
fn look_at_the_clock() {
    let now = Instant::now();
    ALARMS.with(|s| s.borrow_mut().retain(|a| keep(a, now) || {
        unpend();
        false
    }));
}

/// Does the alarm still count? If it is time, its statement is cancelled.
fn keep((at, id, i, limit): &Alarm, now: Instant) -> bool {
    if *limit == Limit::Transaction {
        // (whoever takes the number away first has won: the transaction's
        // end, or this)
        if *at > now {
            return i.0.transaction.load(Ordering::SeqCst) == *id;
        }
        if i.0.transaction.compare_exchange(*id, 0, Ordering::SeqCst, Ordering::SeqCst).is_ok() {
            let _ = i.0.reason.set(TRANSACTION_TIMEOUT);
            i.terminate();
        }
        return false;
    }
    let current = i.0.timer.load(Ordering::SeqCst) == *id;
    if current && *at <= now {
        i.0.timeout.store(true, Ordering::SeqCst);
        i.cancel();
    }
    current && *at > now
}

/// The thread that waits for all sessions' timeouts
#[cfg(not(target_family = "wasm"))]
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
                set.retain(|a| keep(a, now));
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
    #[cfg(target_family = "wasm")]
    look_at_the_clock();
    crate::memory::check_limits(locked, || CURRENT.with(|c| c.borrow().0.pending.load(Ordering::Relaxed)))?;
    CURRENT.with(|c| {
        let c = c.borrow();
        if c.0.pending.load(Ordering::Relaxed) {
            c.reset();
            if c.0.terminated.load(Ordering::SeqCst) {
                let (code, message) = c.reason();
                return Err(PgError::new(code, message));
            }
            if c.0.timeout.swap(false, Ordering::SeqCst) {
                return Err(PgError::new("57014", "canceling statement due to statement timeout"));
            }
            return Err(PgError::new("57014", "canceling statement due to user request"));
        }
        Ok(())
    })
}
