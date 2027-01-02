//! Memory limits. PostgreSQL bounds single values with MaxAllocSize
//! (memutils.h) and sorts and hashes with work_mem, spilling to disk
//! (spill.rs). Other rows are kept in memory here, above all results, so a
//! statement that needs too much fails with 53200, rather than have the
//! kernel kill the server.
//!
//! `CountingAlloc`, the server's global allocator, counts what each thread
//! allocates. A statement runs on one thread, so the thread's count since
//! the statement began is what the statement uses. When that passes the
//! statement limit, or a large statement runs while the whole process is
//! past the server limit, the next check_for_interrupts() raises the error.
//! For the server limit that is one statement at a time: the other large
//! ones pause until its memory is back. If they went on, they would use up
//! any margin before it is, with more threads than processors, and all fail.

use crate::error::{PgError, PgResult, code};
#[cfg(not(target_family = "wasm"))]
use mimalloc::MiMalloc;
#[cfg(target_family = "wasm")]
use std::alloc::System as MiMalloc;
use std::alloc::{GlobalAlloc, Layout};
use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};

/// MaxAllocSize: no value may be longer (1 GB - 1)
pub const MAX_ALLOC_SIZE: usize = 0x3fff_ffff;

/// Header of a varlena, which counts in PostgreSQL's length checks
const VARHDRSZ: usize = 4;

/// The check of repeat(), with the result's length in bytes
pub fn check_result_length(bytes: Option<usize>) -> PgResult<()> {
    match bytes {
        Some(n) if n <= MAX_ALLOC_SIZE - VARHDRSZ => Ok(()),
        _ => Err(PgError::new(code::PROGRAM_LIMIT_EXCEEDED, "requested length too large")),
    }
}

/// palloc()'s check, for a text value of so many bytes
pub fn check_alloc_size(bytes: usize) -> PgResult<()> {
    if bytes <= MAX_ALLOC_SIZE - VARHDRSZ {
        return Ok(());
    }
    Err(PgError::new("XX000", format!("invalid memory alloc request size {}", bytes + VARHDRSZ)))
}

/// enlargeStringInfo()'s check: `buf` is about to grow by `more` bytes
pub fn check_enlarge(buf: &str, more: usize) -> PgResult<()> {
    check_enlarge_len(buf.len(), more)
}

/// The same, given the buffer's length
pub fn check_enlarge_len(len: usize, more: usize) -> PgResult<()> {
    if more < MAX_ALLOC_SIZE - len.min(MAX_ALLOC_SIZE) {
        return Ok(());
    }
    Err(PgError::new(code::PROGRAM_LIMIT_EXCEEDED, format!("string buffer exceeds maximum allowed length ({MAX_ALLOC_SIZE} bytes)"))
        .with_detail(format!("Cannot enlarge string buffer containing {len} bytes by {more} more bytes.")))
}

/// appendStringInfoString()
pub fn append(buf: &mut String, s: &str) -> PgResult<()> {
    check_enlarge(buf, s.len())?;
    buf.push_str(s);
    Ok(())
}

/// binary_encode()'s check of the length it estimates
pub fn check_encoded_length(bytes: usize) -> PgResult<()> {
    if bytes <= MAX_ALLOC_SIZE - VARHDRSZ {
        return Ok(());
    }
    Err(PgError::new(code::PROGRAM_LIMIT_EXCEEDED, "result of encoding conversion is too large"))
}

/// Bytes one statement may use, and the process; no limit until set
static STATEMENT_LIMIT: AtomicIsize = AtomicIsize::new(isize::MAX);
static SERVER_LIMIT: AtomicIsize = AtomicIsize::new(isize::MAX);
/// Bytes allocated by the process, give or take a batch per thread
static TOTAL: AtomicIsize = AtomicIsize::new(0);

/// A statement was picked to give up its memory because the server is past
/// its limit. While it unwinds the other large ones pause.
static VICTIM: AtomicBool = AtomicBool::new(false);

/// Threads add to the totals in batches of this size
const BATCH: isize = 1 << 20;
/// How long a statement pauses for a victim at most, in case that is stuck
const MAX_PAUSE: std::time::Duration = std::time::Duration::from_secs(5);
/// Below this, a statement never makes malloc return free memory
const TRIM_MIN: isize = 16 << 20;

pub fn set_limits(statement: usize, server: usize) {
    STATEMENT_LIMIT.store(statement.min(isize::MAX as usize) as isize, Ordering::Relaxed);
    SERVER_LIMIT.store(server.min(isize::MAX as usize) as isize, Ordering::Relaxed);
}

/// What this thread has allocated, counted from some time on: for
/// differences
pub fn used() -> isize {
    THREAD.with(|t| t.used.get() + t.pending.get())
}

/// The statement gave away so many bytes: another thread will free them
pub fn give_away(bytes: isize) {
    THREAD.with(|t| t.used.set(t.used.get() - bytes));
}

/// Run something that allocates and frees for the storage: what that holds on
/// to is not the statement's, and who frees it is another thread, maybe. It
/// has limits of its own. `given`: bytes of the statement that it takes over
pub fn not_mine<T>(given: isize, f: impl FnOnce() -> T) -> T {
    let before = used();
    let r = f();
    give_away(used() - before + given);
    r
}

/// About what the values of a row take, as the allocator counts it
pub fn of_row(row: &[crate::types::Datum]) -> isize {
    use crate::types::Datum;
    let value = |d: &Datum| match d {
        Datum::Null | Datum::Bool(_) | Datum::Int2(_) | Datum::Int4(_) | Datum::Int8(_) => 0,
        Datum::Text(s) => chunk(s.len()),
        d => {
            let n = crate::storage::codec::encoded_len(std::slice::from_ref(d));
            if n > 32 { chunk(n) } else { 0 }
        }
    };
    chunk(size_of_val(row)) + row.iter().map(value).sum::<isize>()
}

pub fn server_limit() -> usize {
    SERVER_LIMIT.load(Ordering::Relaxed) as usize
}

pub fn statement_limit() -> usize {
    STATEMENT_LIMIT.load(Ordering::Relaxed) as usize
}

/// Nothing here may allocate or need a destructor: the allocator uses it
struct Thread {
    /// not yet added to `used` and TOTAL
    pending: Cell<isize>,
    /// since the statement began
    used: Cell<isize>,
    peak: Cell<isize>,
    /// a statement runs on this thread
    active: Cell<bool>,
    /// which limit it exceeded, until check_for_interrupts() reports it
    over: Cell<Option<Limit>>,
    /// this statement holds VICTIM
    victim: Cell<bool>,
}

#[derive(Clone, Copy, PartialEq)]
enum Limit {
    Statement,
    Server,
    /// another statement gives up its memory: wait for it
    Pause,
}

thread_local! {
    static THREAD: Thread = const {
        Thread { pending: Cell::new(0), used: Cell::new(0), peak: Cell::new(0), active: Cell::new(false), over: Cell::new(None), victim: Cell::new(false) }
    };
}

impl Thread {
    #[cold]
    #[inline(never)]
    fn flush(&self) {
        let n = self.pending.replace(0);
        let total = TOTAL.fetch_add(n, Ordering::Relaxed) + n;
        let used = self.used.get() + n;
        self.used.set(used);
        self.peak.set(self.peak.get().max(used));
        if n <= 0 || !self.active.get() || self.over.get().is_some() {
            return;
        }
        let server = SERVER_LIMIT.load(Ordering::Relaxed);
        let over = if used > STATEMENT_LIMIT.load(Ordering::Relaxed) {
            Limit::Statement
        } else if total > server && used > server / 16 {
            // small statements go on: stopping them would not help
            if self.pick_victim() { Limit::Server } else { Limit::Pause }
        } else {
            return;
        };
        self.over.set(Some(over));
        crate::interrupt::pend();
    }

    fn pick_victim(&self) -> bool {
        if VICTIM.swap(true, Ordering::Relaxed) {
            return false;
        }
        self.victim.set(true);
        true
    }

    fn clear(&self) -> Option<Limit> {
        let over = self.over.take();
        if over.is_some() {
            crate::interrupt::unpend();
        }
        over
    }
}

#[inline(always)]
fn count(bytes: isize) {
    let _ = THREAD.try_with(|t| {
        let n = t.pending.get() + bytes;
        t.pending.set(n);
        // outside -BATCH..=BATCH, in one comparison
        if (n + BATCH) as usize > 2 * BATCH as usize {
            t.flush();
        }
    });
}

/// What malloc() really takes for a request
#[inline(always)]
fn chunk(size: usize) -> isize {
    ((size + 8 + 15) & !15).max(32) as isize
}

pub struct CountingAlloc;

// SAFETY: every call goes to mimalloc unchanged; count() doesn't allocate.
// (inline: the server crate has the allocator's entry points)
unsafe impl GlobalAlloc for CountingAlloc {
    #[inline]
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        count(chunk(l.size()));
        unsafe { MiMalloc.alloc(l) }
    }
    #[inline]
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        count(chunk(l.size()));
        unsafe { MiMalloc.alloc_zeroed(l) }
    }
    #[inline]
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        count(-chunk(l.size()));
        unsafe { MiMalloc.dealloc(p, l) }
    }
    #[inline]
    unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
        count(chunk(new) - chunk(l.size()));
        unsafe { MiMalloc.realloc(p, l, new) }
    }
}

/// While it lives, the current thread's allocations count as a statement's.
pub struct StatementMemory {
    outermost: bool,
}

pub fn begin_statement() -> StatementMemory {
    THREAD.with(|t| {
        let outermost = !t.active.get();
        if outermost {
            t.flush();
            t.used.set(0);
            t.peak.set(0);
            t.active.set(true);
        }
        StatementMemory { outermost }
    })
}

impl Drop for StatementMemory {
    fn drop(&mut self) {
        if !self.outermost {
            return;
        }
        let peak = THREAD.with(|t| {
            t.active.set(false);
            t.clear();
            t.flush();
            // what it held, or what it freed of others': a ROLLBACK
            t.peak.get().max(-t.used.get())
        });
        // the allocator keeps free memory. Returning it takes
        // time, so only do it after a statement that is large for the server,
        // or when a good part of what the process holds is free.
        let server = SERVER_LIMIT.load(Ordering::Relaxed);
        if peak > TRIM_MIN && (peak > server / 8 || much_free()) {
            trim();
        }
        // its memory is free now
        if THREAD.with(|t| t.victim.take()) {
            VICTIM.store(false, Ordering::Relaxed);
        }
    }
}

fn trim() {
    // SAFETY: it may be called at any time
    #[cfg(not(target_family = "wasm"))]
    unsafe { mimalloc::sys::mi_collect(true) };
}

/// Does the process hold much more than what is in use?
fn much_free() -> bool {
    resident().saturating_sub(TOTAL.load(Ordering::Relaxed)) > SERVER_LIMIT.load(Ordering::Relaxed) / 8
}

/// What the process holds in memory, where /proc tells
fn resident() -> isize {
    let pages = std::fs::read_to_string("/proc/self/statm").ok().and_then(|s| s.split(' ').nth(1)?.parse::<isize>().ok());
    pages.unwrap_or(0) * 4096
}

fn error(limit: Limit) -> PgError {
    let mb = |v: &AtomicIsize| v.load(Ordering::Relaxed) >> 20;
    let detail = match limit {
        Limit::Statement => format!("The statement needs more than the {} MB that one statement may use.", mb(&STATEMENT_LIMIT)),
        Limit::Server | Limit::Pause => format!("The server uses more than its {} MB, and this statement is one of the large ones.", mb(&SERVER_LIMIT)),
    };
    PgError::new("53200", "out of memory").with_detail(detail)
}

/// The error for a statement whose input alone is past its limit
pub fn statement_too_large() -> PgError {
    error(Limit::Statement)
}

/// Called by check_for_interrupts() when something is pending. `locked`:
/// the caller holds a lock that others need, so this cannot pause
pub fn check_limits(locked: bool, cancelled: impl Fn() -> bool) -> PgResult<()> {
    THREAD.with(|t| match t.over.get() {
        None => Ok(()),
        Some(Limit::Pause) if locked => {
            // at the next check, unless this is where the memory goes
            if far_over() {
                t.clear();
                return Err(error(Limit::Server));
            }
            Ok(())
        }
        Some(Limit::Pause) => {
            t.clear();
            pause(t, cancelled)
        }
        Some(l) => {
            t.clear();
            Err(error(l))
        }
    })
}

fn over_by() -> isize {
    TOTAL.load(Ordering::Relaxed) - SERVER_LIMIT.load(Ordering::Relaxed)
}

fn far_over() -> bool {
    over_by() > SERVER_LIMIT.load(Ordering::Relaxed) / 8
}

/// Wait until the server is below its limit again. If the victim's memory
/// was not enough, this statement is the next one
fn pause(t: &Thread, cancelled: impl Fn() -> bool) -> PgResult<()> {
    // the time to return what malloc keeps, by one thread
    static TRIMMING: AtomicBool = AtomicBool::new(false);
    if !TRIMMING.swap(true, Ordering::Relaxed) {
        if much_free() {
            trim();
        }
        TRIMMING.store(false, Ordering::Relaxed);
    }
    let start = std::time::Instant::now();
    while over_by() > 0 && !cancelled() {
        if t.pick_victim() || (start.elapsed() > MAX_PAUSE && far_over()) {
            return Err(error(Limit::Server));
        }
        if start.elapsed() > MAX_PAUSE {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    Ok(())
}
