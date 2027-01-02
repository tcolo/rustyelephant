//! Storage engine modeled on OrioleDB.
//!
//! * index-organized B+-trees with dual pointers ([`btree`])
//! * MVCC through an undo log: the newest version of a row lives in the
//!   page, older versions form a chain of undo records; 64-bit transaction
//!   ids (oxid) and commit sequence numbers (CSN) for snapshots
//! * row-level WAL written as one group per commit ([`wal`])
//! * no VACUUM: once no snapshot needs the undo record of a deleted row, the
//!   row leaves its page, and a page that has become sparse is merged with
//!   the one beside it ([`Inner::purge`]); checkpoints move blocks away from
//!   the end of a file that is mostly free, and cut it off
//! * copy-on-write checkpoints: modified pages (and their parents) are
//!   written to free blocks; a new checkpoint becomes current by atomically
//!   replacing the control file, so storage always holds a consistent image.
//!   Others go on meanwhile, but for a moment ([`Storage::checkpoint`])
//!
//! Differences from OrioleDB, for now: one engine-wide lock instead of
//! lock-free page reads; checkpoint images contain committed versions only,
//! so the undo log never needs to outlive the server. What does not fit into
//! memory of a transaction goes to temporary files: old versions ([`undo`]),
//! pages with changes ([`Btrees::sweep`]), and its log ([`wal::OpLog`]).
//!
//! Large values are in trees of their own ([`toast`]).
//!
//! Portions Copyright (c) 2021-2026, Oriole DB Inc.
//! Portions Copyright (c) 2025-2026, Supabase Inc.

pub mod btree;
pub mod codec;
pub mod locks;
pub mod predicate;
pub mod space;
mod pglz;
pub mod toast;
mod undo;
pub mod wal;

use std::sync::Arc;
use btree::{BlockNo, Body, Btrees, Downlink, LeafTuple, Oxid, PageId, Shared, TreeId, TupleHdr, UndoLoc, Walk};
use codec::{Key, Reader};
pub use locks::{LockInfo, LockMode, LockTarget};
use locks::{Blocker, Locks};
use crate::catalog::Row;
use crate::error::{PgError, PgResult};
use std::cmp::Ordering;
use std::cell::{Cell, RefCell};
use crate::fast::HashMap;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::borrow::Cow;
use undo::{Runs, Undo, UndoRec};
use wal::{OpLog, Synced, WalOp, WalRecord, WalWriter};

/// Tree holding the system catalog (table definitions).
pub const CATALOG_TREE: TreeId = 1;
/// The trees of large objects: a row for each, and their pages (large.rs).
/// They have the oids of pg_largeobject_metadata and pg_largeobject
pub const LARGE_OBJECTS: TreeId = 2995;
pub const LARGE_PAGES: TreeId = 2613;
/// First OID handed out to user objects (FirstNormalObjectId).
/// None: a row stays as it is; else the rules for its large values, if they
/// are not the usual ones
type Large = Option<Option<toast::Rules>>;

/// Large values of a batch of rows: no more rows after so many bytes
const MOST_AT_ONCE: usize = 8 << 20;
pub const FIRST_NORMAL_OID: u32 = 16384;
/// SQLSTATE used internally to ask the caller to wait for a row lock.
pub const WAIT_SQLSTATE: &str = "XXW01";
/// Column number used for the hidden ctid sequence of tables without a primary key.
pub const CTID_SEQ: u16 = u16::MAX;

pub type Csn = u64;

#[derive(Debug, Clone, Copy, PartialEq)]
enum XState {
    InProgress,
    Committed(Csn),
    Aborted,
}

/// A transaction. Owned by the session; passed to every storage call.
///
/// A statement can run functions that write, while it reads: the calls
/// share the handle, so what changes is in cells.
#[derive(Debug)]
pub struct Txn {
    oxid: Cell<Oxid>,
    /// repeatable-read snapshot: sees commits with csn <= snapshot
    snapshot: Cell<Csn>,
    /// has it told its number? (pg_current_xact_id())
    pub known: Cell<bool>,
    /// its own changes from here on are not visible to it: those of the
    /// running statement, if that has several parts
    hide: Cell<UndoLoc>,
    /// where the changes of the running statement start
    started: Cell<UndoLoc>,
    /// the undo records of functions that the running statement called
    called: RefCell<Vec<(UndoLoc, UndoLoc)>>,
    /// set when a write hit a row locked by another transaction: that, and
    /// how much it had undone by then
    wait_on: RefCell<Option<Wait>>,
    /// the session it runs in
    pid: i32,
    /// lock_timeout in milliseconds; 0: none
    lock_timeout: Cell<u64>,
    /// deadlock_timeout: how long an automatic ANALYZE may be in the way
    patience: Cell<u64>,
    /// synchronous_commit = off: its commit does not wait until it is on
    /// disk. A crash may lose it, but nothing before it
    pub relaxed: Cell<bool>,
    /// session-level advisory locks that the running statement has taken
    session_locks: RefCell<Vec<(LockTarget, LockMode)>>,
    /// the table lock it has queued for
    queued_lock: Cell<Option<LockTarget>>,
    /// the locks on tables it has, by mode
    tables: RefCell<BTreeMap<TreeId, u16>>,
    /// the row in whose queue it is
    queued: RefCell<Option<LockTag>>,
    /// READ COMMITTED: a row changed since the snapshot is no error
    read_committed: Cell<bool>,
    /// a check for duplicates met a row committed since the snapshot
    met_newer: Cell<bool>,
    recheck: Cell<Recheck>,
    /// the rows being written are locked, and their latest versions known
    latest: Cell<bool>,
    done: RefCell<Done>,
    /// commit() or abort() has it
    ended: Cell<bool>,
    /// see [`Txn::reader`]
    reader: Cell<bool>,
    /// SERIALIZABLE: what it reads and writes is followed
    serial: Cell<Serial>,
    /// PredicateLockingNeededForRelation(): not of these trees
    exempt: RefCell<BTreeSet<TreeId>>,
}

/// What an UPDATE or DELETE does at READ COMMITTED about a row that has
/// changed since its snapshot
#[derive(Debug, Clone, Copy, PartialEq, Default)]
enum Recheck {
    /// start over with a new snapshot
    #[default]
    No,
    /// the same, but it could go on with the latest version of the row
    Could,
    /// it locks each row that it finds, and goes on with the latest version
    /// if that still qualifies (EvalPlanQual)
    On,
}

/// MySerializableXact
#[derive(Debug, Clone, Copy, PartialEq, Default)]
enum Serial {
    /// it is not serializable, or has no snapshot yet
    #[default]
    No,
    Tracked(predicate::Id),
    /// it is read-only, and safe without that
    Safe,
}

thread_local! {
    /// transactions of statements that panicked, for abort_lost()
    static LOST: RefCell<Vec<Txn>> = const { RefCell::new(Vec::new()) };
}

impl Drop for Txn {
    fn drop(&mut self) {
        if !self.ended.get() && std::thread::panicking() {
            let mut t = Txn::new(self.oxid.get(), self.snapshot.get(), self.pid);
            std::mem::swap(&mut t, self);
            self.ended.set(true);
            let _ = LOST.try_with(|l| l.borrow_mut().push(t));
        }
    }
}

impl Txn {
    /// For a thread that reads with it: it sees the same, but it cannot
    /// write, and it has the locks that this one has now. None: its reads
    /// have to be noted
    pub fn reader(&self) -> Option<Txn> {
        // (nor has a worker any of its own)
        if matches!(self.serial.get(), Serial::Tracked(_)) || self.is_reader() {
            return None;
        }
        let t = Txn::new(self.oxid.get(), self.snapshot.get(), self.pid);
        t.ended.set(true);
        t.reader.set(true);
        t.known.set(self.known.get());
        t.hide.set(self.hide.get());
        t.started.set(self.started.get());
        t.read_committed.set(self.read_committed.get());
        *t.called.borrow_mut() = self.called.borrow().clone();
        *t.tables.borrow_mut() = self.tables.borrow().clone();
        Some(t)
    }

    /// Is it one of those? (IsParallelWorker())
    pub fn is_reader(&self) -> bool {
        self.reader.get()
    }
}

/// What a transaction has done so far
#[derive(Debug, Default)]
struct Done {
    undo: Runs,
    ops: OpLog,
    created: Vec<TreeId>,
    dropped: Vec<TreeId>,
    /// trees whose files go to another tablespace
    placed: Vec<(TreeId, u32)>,
    /// tables whose index set this transaction changes (CREATE/DROP INDEX);
    /// it holds a lock on them until it ends
    ddl: Vec<TreeId>,
    /// table locks and transaction-level advisory locks, oldest first
    locks: Vec<(LockTarget, LockMode)>,
    /// trees this transaction has written (for the DDL lock's writer set)
    wrote: BTreeSet<TreeId>,
    /// row locks taken, oldest first
    row_locks: Vec<LockTag>,
    /// LISTEN, NOTIFY and UNLISTEN
    notes: crate::notify::Pending,
    /// the large objects that it has open
    large: crate::large::Open,
}

impl Txn {
    fn new(oxid: Oxid, snapshot: Csn, pid: i32) -> Txn {
        Txn { oxid: Cell::new(oxid), snapshot: Cell::new(snapshot), known: Cell::new(false), hide: Cell::new(UndoLoc::MAX), started: Cell::new(UndoLoc::MAX), called: RefCell::default(), wait_on: RefCell::default(), pid, lock_timeout: Cell::new(0), patience: Cell::new(1000), relaxed: Cell::new(false), session_locks: RefCell::default(), queued_lock: Cell::new(None), tables: RefCell::default(), read_committed: Cell::new(false), met_newer: Cell::new(false), recheck: Cell::default(), latest: Cell::new(false), queued: RefCell::default(), done: RefCell::default(), ended: Cell::new(false), reader: Cell::new(false), serial: Cell::default(), exempt: RefCell::default() }
    }

    /// what read_version() needs to know its versions
    fn own(&self) -> (Oxid, UndoLoc) {
        (self.oxid.get(), self.hide.get())
    }

    pub fn oxid(&self) -> Oxid {
        self.oxid.get()
    }

    /// A handle without a transaction, for [`Txn::swap`]
    pub fn none(pid: i32) -> Txn {
        let t = Txn::new(0, 0, pid);
        t.ended.set(true);
        t
    }

    /// The two handles change their transactions: a procedure that commits
    /// goes on with another one, while those that called it hold the handle
    pub fn swap(&self, other: &Txn) {
        self.oxid.swap(&other.oxid);
        self.snapshot.swap(&other.snapshot);
        self.known.swap(&other.known);
        self.hide.swap(&other.hide);
        self.started.swap(&other.started);
        self.called.swap(&other.called);
        self.wait_on.swap(&other.wait_on);
        self.lock_timeout.swap(&other.lock_timeout);
        self.patience.swap(&other.patience);
        self.session_locks.swap(&other.session_locks);
        self.queued_lock.swap(&other.queued_lock);
        self.tables.swap(&other.tables);
        self.queued.swap(&other.queued);
        self.read_committed.swap(&other.read_committed);
        self.met_newer.swap(&other.met_newer);
        self.recheck.swap(&other.recheck);
        self.done.swap(&other.done);
        self.ended.swap(&other.ended);
        self.serial.swap(&other.serial);
        self.exempt.swap(&other.exempt);
    }

    pub fn snapshot(&self) -> Csn {
        self.snapshot.get()
    }

    /// The large objects that the transaction has open
    pub fn large<T>(&self, f: impl FnOnce(&mut crate::large::Open) -> T) -> T {
        f(&mut self.done.borrow_mut().large)
    }

    pub fn set_read_committed(&self, yes: bool) {
        self.read_committed.set(yes);
    }

    pub fn read_committed(&self) -> bool {
        self.read_committed.get()
    }

    /// Is an UPDATE or DELETE that can go on with the latest versions of its
    /// rows to do so? Most never meet a changed row, and locking all of them
    /// first takes time: that is for the second attempt, unless it locks
    /// them anyway
    pub fn rechecks(&self, anyway: bool) -> bool {
        if !self.read_committed.get() {
            return false;
        }
        if self.recheck.get() == Recheck::No {
            self.recheck.set(Recheck::Could);
        }
        anyway || self.recheck.get() == Recheck::On
    }

    /// This one cannot
    pub fn cannot_recheck(&self) {
        if self.recheck.get() == Recheck::Could {
            self.recheck.set(Recheck::No);
        }
    }

    /// The statement met a changed row: is it worth to run it again with the
    /// same snapshot, and lock the rows? What it waits for is found again
    pub fn start_recheck(&self) -> bool {
        let yes = self.recheck.get() == Recheck::Could;
        self.recheck.set(if yes { Recheck::On } else { Recheck::No });
        if yes {
            self.wait_on.take();
        }
        yes
    }

    pub fn end_recheck(&self) {
        self.recheck.set(Recheck::No);
    }

    /// Write rows; `latest`: they are locked by [`Storage::latest_row`]
    pub fn writing<T>(&self, latest: bool, f: impl FnOnce() -> T) -> T {
        let before = self.latest.replace(latest);
        let r = f();
        self.latest.set(before);
        r
    }
}

/// Savepoint inside a transaction (used for statement-level retry).
#[derive(Debug, Clone, Copy)]
pub struct Mark {
    /// trees written
    wrote: usize,
    undo: usize,
    ops: usize,
    created: usize,
    dropped: usize,
    placed: usize,
    locks: usize,
    row_locks: usize,
    notes: usize,
    large: usize,
}

/// The statement that calls a function, while that runs one of its own
#[derive(Debug, Clone, Copy)]
pub struct Caller {
    /// where the changes of the function start
    from: UndoLoc,
    hide: UndoLoc,
    started: UndoLoc,
    changes: usize,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum WriteMode {
    Insert,
    Update,
    Delete,
    /// Delete, of a row whose key changes: it is inserted again
    Move,
}

/// LockClauseStrength, weakest first
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum LockStrength {
    KeyShare,
    Share,
    NoKeyUpdate,
    Update,
}

impl LockStrength {
    /// LCS_asString()
    pub fn name(self) -> &'static str {
        match self {
            LockStrength::KeyShare => "FOR KEY SHARE",
            LockStrength::Share => "FOR SHARE",
            LockStrength::NoKeyUpdate => "FOR NO KEY UPDATE",
            LockStrength::Update => "FOR UPDATE",
        }
    }

    /// The conflict table of row locks (tupleLockExtraInfo and the lock
    /// modes behind it)
    fn conflicts(self, o: LockStrength) -> bool {
        match self.min(o) {
            LockStrength::KeyShare => self.max(o) == LockStrength::Update,
            LockStrength::Share => self.max(o) >= LockStrength::NoKeyUpdate,
            _ => true,
        }
    }
}

/// What became of locking a row
#[derive(Debug)]
pub enum RowLock {
    /// locked, and as the snapshot shows it
    Done,
    /// locked; another transaction has changed it since the snapshot: this
    /// is its latest version
    Changed(Row),
    /// another transaction has deleted it since the snapshot
    Gone,
    /// this statement has changed it itself
    Own,
    /// a running transaction is in the way (what `Storage::wait` waits for)
    Busy,
}

/// A row lock that a transaction holds: with KEY SHARE, the columns that
/// nobody else may change
#[derive(Debug, Clone)]
struct RowLockHeld {
    by: Oxid,
    strength: LockStrength,
    cols: Vec<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Write {
    Done,
    /// insert found a live row with the same key
    Duplicate,
    /// update/delete found no live row
    NotFound,
}

/// One of the writes of [`Storage::write_all`]
pub struct Op {
    pub tree: TreeId,
    pub key: Key,
    pub mode: WriteMode,
    pub row: Option<Row>,
    /// as for write_row(); None: an entry of an index, which has none
    pub large: Large,
    /// see insert_unless()
    pub unless: Option<KeyRange>,
    /// it belongs to the last row before it: not without that
    pub entry: bool,
    /// if it cannot be done, neither can the rest
    pub stops: bool,
}

#[derive(Debug, PartialEq)]
pub enum Outcome {
    Is(Write),
    /// there is another one in the range, and who holds that
    Other(Key, Option<Oxid>),
    /// the row of this entry was not written
    Skipped,
}

#[derive(Debug, Clone)]
pub struct Options {
    /// checkpoint after this much WAL
    pub checkpoint_wal_bytes: u64,
    /// evict clean pages beyond this many in-memory pages
    pub max_pages: usize,
    /// fsync WAL at commit
    pub sync_commit: bool,
}

impl Default for Options {
    fn default() -> Self {
        Options { checkpoint_wal_bytes: 64 << 20, max_pages: 65536, sync_commit: true }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Stats {
    pub checkpoint: u64,
    pub pages_in_memory: usize,
    pub pages_loaded: u64,
    pub undo_records: usize,
    pub last_csn: Csn,
    /// since the server started
    pub checkpoints: u64,
    pub wal_records: u64,
    pub wal_bytes: u64,
}

impl Stats {
    /// WAL records and bytes, and checkpoints, since the server started
    pub fn counters(&self) -> [i64; 3] {
        [self.wal_records as i64, self.wal_bytes as i64, self.checkpoints as i64]
    }
}

/// What a session waits for
#[derive(Debug, Clone)]
enum Wait {
    /// a transaction, until it ends
    Txn(Oxid),
    /// a transaction that has changed or locked a row, until it ends or
    /// undoes that; with the lock we want
    Row(LockTag, Oxid, LockStrength),
    /// a transaction that waits for the same row, and came first
    Queue(LockTag, Oxid),
    /// a table or advisory lock
    Lock(LockTarget, LockMode),
}

struct Inner {
    bt: Btrees,
    xacts: HashMap<Oxid, XState>,
    /// running transactions and their snapshots
    active: BTreeMap<Oxid, Csn>,
    next_oxid: Oxid,
    /// the first transaction since the start, and those that were undone
    first_oxid: Oxid,
    undone: BTreeSet<Oxid>,
    last_csn: Csn,
    undo: Undo,
    /// room() has not found enough: not again before there are so many pages
    crowded: usize,
    /// rows that nobody can see any more, to be taken out of their pages
    purge: VecDeque<(TreeId, Key)>,
    /// waits-for graph for deadlock detection
    /// by session
    waits: HashMap<i32, Wait>,
    /// the session (pid) running each transaction
    owners: HashMap<Oxid, i32>,
    wal: Option<WalWriter>,
    synced: Arc<Synced>,
    /// commits that are in the log, but maybe not on disk yet. Nobody sees
    /// them before that, and they become visible in their order
    committing: VecDeque<Committing>,
    /// some of them that will not make it
    lost: BTreeSet<Oxid>,
    seqs: BTreeMap<(TreeId, u16), i64>,
    /// sequence objects: (last_value, log_cnt, is_called)
    seq_state: BTreeMap<(TreeId, u16), SeqVal>,
    next_oid: u32,
    pending_drops: Vec<(TreeId, Csn)>,
    /// files of trees whose drop was redone by recovery: the current
    /// checkpoint's image still names them, so they go only once the next
    /// checkpoint is current
    dead_files: Vec<PathBuf>,
    /// the current image, and the log's file: there are more than one from
    /// the image on while a checkpoint is being written, or after it failed
    chkp: u64,
    wal_no: u64,
    /// which checkpoint has written the map of each tree of the image
    maps: BTreeMap<TreeId, u64>,
    dir: Option<PathBuf>,
    opts: Options,
    commits_since_prune: u32,
    /// csn of the latest committed write per tree
    last_write: HashMap<TreeId, Csn>,
    /// csn of the latest committed index-set change per table
    ddl_change: HashMap<TreeId, Csn>,
    /// table and advisory locks
    locks: Locks,
    /// row locks: those of SELECT FOR ..., and KEY SHARE on referenced rows
    row_locks: BTreeMap<LockTag, Vec<RowLockHeld>>,
    /// those who wait for a row, first come first served (the heavyweight
    /// tuple lock)
    queues: BTreeMap<LockTag, Vec<Oxid>>,
    /// what serializable transactions have read
    predicates: predicate::Predicates,
}

/// A commit on its way to the disk, and what it changes for others
struct Committing {
    /// where its record ends in the log
    end: u64,
    csn: Csn,
    oxid: Oxid,
    serial: Option<predicate::Id>,
    written: BTreeSet<TreeId>,
    ddl: Vec<TreeId>,
    dropped: Vec<TreeId>,
}

/// A row, as the tag of its locks
#[derive(Debug, Clone)]
struct LockTag(TreeId, Key);
impl Ord for LockTag {
    fn cmp(&self, o: &Self) -> Ordering {
        self.0.cmp(&o.0).then_with(|| codec::cmp_keys(&self.1, &o.1))
    }
}
impl PartialOrd for LockTag {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}
impl PartialEq for LockTag {
    fn eq(&self, o: &Self) -> bool {
        self.cmp(o) == Ordering::Equal
    }
}
impl Eq for LockTag {}

fn columns_differ(a: &Row, b: &Row, cols: &[usize]) -> bool {
    let pick = |r: &Row| cols.iter().map(|&c| r.get(c).cloned().unwrap_or(crate::types::Datum::Null)).collect::<Vec<_>>();
    codec::cmp_keys(&pick(a), &pick(b)) != Ordering::Equal
}

/// Something changed that others may wait for. Who waits looks at the number
/// while he has the storage, and then waits until there is another one
#[derive(Default)]
struct Signal {
    changes: Mutex<u64>,
    cv: Condvar,
}

impl Signal {
    fn now(&self) -> u64 {
        *self.changes.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn notify_all(&self) {
        *self.changes.lock().unwrap_or_else(|p| p.into_inner()) += 1;
        self.cv.notify_all();
    }

    /// (not with the storage locked)
    fn wait(&self, seen: u64, most: std::time::Duration) {
        let g = self.changes.lock().unwrap_or_else(|p| p.into_inner());
        drop(self.cv.wait_timeout_while(g, most, |n| *n == seen));
    }
}

pub struct Storage {
    /// Readers share it, as long as what they need is in memory; see
    /// [`Storage::look`]
    inner: RwLock<Inner>,
    cv: Signal,
    /// who writes a checkpoint (locked before `inner`)
    checkpointing: Mutex<()>,
    /// what size() found (locked after `inner`)
    sizes: Mutex<HashMap<TreeId, Known>>,
    /// the messages between sessions (locked after `inner`)
    pub notifications: crate::notify::Queue,
}

/// The size of a tree when it was measured
struct Known {
    write: Csn,
    leaves: usize,
    rows: f64,
    pages: f64,
}

fn io_err(e: std::io::Error) -> PgError {
    PgError::new("58030", format!("could not access storage: {e}"))
}

fn concurrent_delete() -> PgError {
    PgError { message: "could not serialize access due to concurrent delete".into(), ..serialization_failure() }
}

pub fn serialization_failure() -> PgError {
    PgError::new(crate::error::code::SERIALIZATION_FAILURE, "could not serialize access due to concurrent update")
}

/// What decides which version of a tuple a snapshot sees, apart from the
/// trees, so that a scan can look at the tuples where they are
#[derive(Clone, Copy)]
struct Versions<'a> {
    xacts: &'a HashMap<Oxid, XState>,
    undo: &'a Undo,
}

impl Versions<'_> {
    fn xstate(&self, x: Oxid) -> XState {
        if x == 0 {
            return XState::Committed(0);
        }
        // pruned entries are old commits, visible to everyone
        self.xacts.get(&x).copied().unwrap_or(XState::Committed(0))
    }

    fn visible(&self, h: &TupleHdr, own: (Oxid, UndoLoc), snap: Csn) -> bool {
        if own.0 != 0 && h.xact == own.0 {
            return h.undo < own.1;
        }
        matches!(self.xstate(h.xact), XState::Committed(c) if c <= snap)
    }

    /// A deleted row that no snapshot can see any more
    fn dead(&self, t: &LeafTuple, horizon: Csn) -> bool {
        t.hdr.deleted && matches!(self.xstate(t.hdr.xact), XState::Committed(c) if c <= horizon)
    }

    /// Walk the version chain to the version visible to (own, snap); own:
    /// a transaction, and where those of its changes start that it does
    /// not see
    fn read_version(&self, t: &LeafTuple, own: (Oxid, UndoLoc), snap: Csn) -> Option<Row> {
        self.version(t, own, snap).map(Cow::into_owned)
    }

    /// HeapCheckForSerializableConflictOut(): the transactions whose versions
    /// of a tuple are passed over on the way to the one that is seen
    fn passed(&self, t: &LeafTuple, own: (Oxid, UndoLoc), snap: Csn, out: &mut BTreeSet<Oxid>) {
        let mut hdr = Cow::Borrowed(&t.hdr);
        while !self.visible(&hdr, own, snap) {
            if hdr.xact != own.0 {
                out.insert(hdr.xact);
            }
            let Some(h) = self.undo.get(hdr.undo).and_then(|r| r.prev.as_ref().map(|p| p.0.clone())) else { return };
            hdr = Cow::Owned(h);
        }
    }

    fn version<'t>(&'t self, t: &'t LeafTuple, own: (Oxid, UndoLoc), snap: Csn) -> Option<Cow<'t, Row>> {
        if self.visible(&t.hdr, own, snap) {
            return (!t.hdr.deleted).then_some(Cow::Borrowed(&t.row));
        }
        let mut at = t.hdr.undo;
        loop {
            let (hdr, row) = match self.undo.get(at)? {
                Cow::Borrowed(r) => r.prev.as_ref().map(|(h, r, _)| (Cow::Borrowed(h), Cow::Borrowed(r)))?,
                Cow::Owned(r) => r.prev.map(|(h, r, _)| (Cow::Owned(h), Cow::Owned(r)))?,
            };
            if self.visible(&hdr, own, snap) {
                return (!hdr.deleted).then_some(row);
            }
            at = hdr.undo;
        }
    }
}

/// The columns of a row that are read; the others are NULL
fn some_of(row: &Row, keep: Option<&[bool]>) -> Row {
    match keep {
        Some(k) => row.iter().enumerate().map(|(i, d)| if k.get(i) == Some(&false) { crate::types::Datum::Null } else { d.clone() }).collect(),
        None => row.clone(),
    }
}

/// What a scan reads, for the predicate locks
enum Read<'a> {
    Tree,
    Part(KeyRange),
    Range(&'a KeyRange),
    Key(&'a [crate::types::Datum]),
}

impl Inner {
    /// SerializationNeededForRead()
    fn tracked(&mut self, txn: &Txn, tree: TreeId) -> Option<predicate::Id> {
        let Serial::Tracked(id) = txn.serial.get() else { return None };
        if tree == CATALOG_TREE || tree & toast::TOAST != 0 || txn.exempt.borrow().contains(&tree) {
            return None;
        }
        if self.predicates.is_safe(id) {
            self.predicates.release(id, false);
            txn.serial.set(Serial::Safe);
            return None;
        }
        Some(id)
    }

    /// A serializable transaction has read this, and passed over versions
    /// that these others made
    fn has_read(&mut self, id: predicate::Id, tree: TreeId, what: Read, passed: BTreeSet<Oxid>) -> PgResult<()> {
        self.predicates.may_read(id)?;
        match what {
            Read::Tree => self.predicates.lock_tree(id, tree),
            Read::Part(r) => self.predicates.lock_range(id, tree, KeyRange { after: None, ..r }),
            Read::Range(r) => self.predicates.lock_range(id, tree, KeyRange { after: None, ..r.clone() }),
            Read::Key(k) => self.predicates.lock_key(id, tree, k),
        }
        passed.into_iter().try_for_each(|w| self.predicates.conflict_out(id, w))
    }

    /// CheckForSerializableConflictIn(). `over`: who wrote the version that
    /// is changed
    fn will_write(&mut self, txn: &Txn, tree: TreeId, key: Option<&[crate::types::Datum]>, over: Option<Oxid>) -> PgResult<()> {
        match txn.serial.get() {
            Serial::Tracked(id) if tree != CATALOG_TREE && tree & toast::TOAST == 0 => self.predicates.conflict_in(id, tree, key, over),
            _ => Ok(()),
        }
    }

    fn end_tracking(&mut self, txn: &Txn, commit: bool) {
        if txn.serial.get() != Serial::No {
            self.predicates.forget_snapshot(txn.oxid());
        }
        if let Serial::Tracked(id) = txn.serial.replace(Serial::No) {
            self.predicates.release(id, commit);
        }
    }

    fn versions(&self) -> Versions<'_> {
        Versions { xacts: &self.xacts, undo: &self.undo }
    }

    /// The trees, and what tells their tuples' versions apart
    fn split(&mut self) -> (&mut Btrees, Versions<'_>) {
        (&mut self.bt, Versions { xacts: &self.xacts, undo: &self.undo })
    }

    fn xstate(&self, x: Oxid) -> XState {
        self.versions().xstate(x)
    }

    fn read_version(&self, t: &LeafTuple, own: (Oxid, UndoLoc), snap: Csn) -> Option<Row> {
        self.versions().read_version(t, own, snap)
    }

    /// The same, with the columns `cols` as they are (see [`toast`])
    fn key_version(&mut self, tree: TreeId, t: &LeafTuple, own: (Oxid, UndoLoc), snap: Csn, cols: &[usize]) -> PgResult<Option<Row>> {
        let mut r = self.read_version(t, own, snap);
        undo::check()?;
        if let Some(r) = &mut r {
            self.whole(tree, &t.key, r, Some(cols))?;
        }
        Ok(r)
    }

    fn horizon(&self) -> Csn {
        self.active.values().min().copied().unwrap_or(self.last_csn)
    }

    /// Release undo records and transaction-status entries no snapshot needs.
    /// (Many rows that were deleted: purge() does the rest, step by step)
    fn trim(&mut self) {
        let h = self.horizon();
        self.trim_undo(h);
        self.commits_since_prune += 1;
        if self.commits_since_prune >= 1024 {
            self.commits_since_prune = 0;
            self.xacts.retain(|_, s| !matches!(s, XState::Committed(c) if *c <= h));
        }
    }

    fn trim_undo(&mut self, horizon: Csn) {
        while self.purge.len() < 50_000
            && let Some(w) = self.undo.first_writer()
            && matches!(self.xstate(w), XState::Committed(c) if c <= horizon) | (self.xstate(w) == XState::Aborted)
        {
            // (what cannot be read is done without)
            self.purge.extend(self.undo.pop_front().ok().flatten());
        }
    }

    /// Too many pages in memory, or too much undo: some goes to files. Only
    /// while nobody has found his way to a page
    fn room(&mut self) -> PgResult<()> {
        if self.dir.is_none() {
            return Ok(());
        }
        crate::memory::not_mine(0, || self.make_room())
    }

    fn make_room(&mut self) -> PgResult<()> {
        self.undo.spill(self.opts.max_pages.saturating_mul(btree::BLCKSZ) / 2)?;
        let n = self.bt.page_count();
        if n <= self.opts.max_pages.max(self.crowded) {
            return Ok(());
        }
        let step = (self.opts.max_pages / 16).max(8);
        let want = n - self.opts.max_pages + step;
        let horizon = self.horizon();
        let Inner { bt, xacts, undo, .. } = &mut *self;
        let v = Versions { xacts, undo };
        let r = bt.sweep(want, &|t| matches!(v.xstate(t.hdr.xact), XState::Committed(c) if c <= horizon));
        let n = self.bt.page_count();
        self.crowded = if n > self.opts.max_pages { n + step } else { 0 };
        r.map(|_| ())
    }

    /// What VACUUM does in PostgreSQL: take rows that nobody can see any more
    /// out of their pages, and merge pages that have become sparse. trim()
    /// says which rows, so nothing has to be searched. At most so many pages;
    /// true: there is more to do
    fn purge(&mut self, pages: usize) -> bool {
        let horizon = self.horizon();
        let mut cleaned = 0;
        // (most rows go with another one, but each has to be looked at)
        for _ in 0..pages.saturating_mul(32) {
            if cleaned == pages {
                break;
            }
            if self.purge.is_empty() {
                self.trim_undo(horizon);
            }
            let Some((tree, key)) = self.purge.pop_front() else { return false };
            let _ = self.room();
            // (a page that is as its block has it has no such rows)
            let Some((path, leaf)) = self.bt.changed_leaf(tree, &key) else { continue };
            // it has gone with another one of its page, or was rolled back
            if !matches!(self.bt.body(leaf), Body::Leaf(items) if items.binary_search_by(|t| codec::cmp_keys(&t.key, &key)).is_ok_and(|i| self.versions().dead(&items[i], horizon))) {
                let _ = self.bt.merge(tree, path, leaf);
                continue;
            }
            cleaned += 1;
            let (lo, hi) = self.bt.bounds(&path);
            // those beside it go with it
            while self.purge.pop_front_if(|n| n.0 == tree && lo.as_ref().is_none_or(|k| codec::cmp_keys(k, &n.1).is_le()) && hi.as_ref().is_none_or(|k| codec::cmp_keys(&n.1, k).is_lt())).is_some() {}
            let Inner { bt, xacts, undo, .. } = &mut *self;
            let v = Versions { xacts, undo };
            bt.clean_leaf(leaf, &|t| v.dead(t, horizon));
            // (a page beside it that cannot be read is no reason to fail:
            // nothing has changed then)
            let _ = bt.merge(tree, path, leaf);
        }
        !self.purge.is_empty()
    }

    fn rollback_entries(&mut self, entries: Runs) -> PgResult<()> {
        let mut log = undo::Back::default();
        for loc in entries.back() {
            let rec = self.undo.back(loc, &mut log)?.expect("undo record of a running transaction");
            let (tree, key) = (rec.tree, rec.key);
            if !self.bt.has_tree(tree) {
                continue;
            }
            // (without room, it goes on with more memory)
            let _ = self.room();
            match rec.prev {
                Some((hdr, row, reserve)) => {
                    // (it may have been its turn while it was hidden)
                    if hdr.deleted {
                        self.purge.push_back((tree, key.clone()));
                    }
                    let l = self.bt.locate(tree, &key)?;
                    let i = l.pos.expect("rolled-back tuple exists");
                    self.bt.replace(l.leaf, i, LeafTuple { key, hdr, row, reserve });
                }
                None => {
                    self.bt.remove(tree, &key)?;
                    self.purge.push_back((tree, key));
                }
            }
        }
        Ok(())
    }

    fn commit_conflicts(&self, txn: &Txn, since: usize) -> PgResult<bool> {
        let changed = |t: &TreeId| self.ddl_change.get(t).is_some_and(|c| *c > txn.snapshot.get()) || self.committing.iter().any(|c| c.ddl.contains(t));
        let written = |t: &TreeId| self.last_write.get(t).is_some_and(|c| *c > txn.snapshot.get()) || self.committing.iter().any(|c| c.written.contains(t));
        Ok(txn.done.borrow().ops.trees(since)?.iter().any(changed) || txn.done.borrow().ddl.iter().any(written))
    }

    /// ProcArrayEndTransaction(): the commits up to `end` in the log are on
    /// disk, and visible from now on
    fn finish_commits(&mut self, end: u64) {
        while let Some(c) = self.committing.pop_front_if(|c| c.end <= end) {
            self.last_csn = c.csn;
            if let Some(id) = c.serial {
                self.predicates.release(id, true);
            }
            for t in c.written.into_iter().filter(|t| t & toast::TOAST == 0) {
                self.last_write.insert(t, c.csn);
            }
            for t in c.ddl {
                self.ddl_change.insert(t, c.csn);
            }
            self.xacts.insert(c.oxid, XState::Committed(c.csn));
            self.active.remove(&c.oxid);
            self.owners.remove(&c.oxid);
            self.pending_drops.extend(c.dropped.into_iter().map(|d| (d, c.csn)));
        }
    }

    /// Was a deleted row deleted because its key changed? (Or is that no
    /// longer known?)
    fn went_elsewhere(&self, t: &LeafTuple) -> bool {
        self.undo.get(t.hdr.undo).is_none_or(|u| u.moved)
    }

    /// Another transaction whose lock on the row is in the way of this one
    fn lock_holder(&self, txn: &Txn, tag: &LockTag, strength: LockStrength) -> Option<Oxid> {
        if self.row_locks.is_empty() {
            return None;
        }
        self.row_locks.get(tag)?.iter().find(|h| h.by != txn.oxid() && h.strength.conflicts(strength)).map(|h| h.by)
    }

    fn take_row_lock(&mut self, txn: &Txn, tree: TreeId, key: &Key, strength: LockStrength, cols: &[usize]) {
        let cols = if strength == LockStrength::KeyShare { cols } else { &[] };
        let tag = LockTag(tree, key.clone());
        let held = self.row_locks.entry(tag.clone()).or_default();
        let covers = |h: &RowLockHeld| h.by == txn.oxid() && (h.strength > strength || (h.strength == strength && cols.iter().all(|c| h.cols.contains(c))));
        if !held.iter().any(covers) {
            held.push(RowLockHeld { by: txn.oxid(), strength, cols: cols.to_vec() });
            txn.done.borrow_mut().row_locks.push(tag);
        }
    }

    /// Release the row locks taken after the first `keep`.
    fn release_row_locks(&mut self, txn: &Txn, keep: usize) {
        let list = txn.done.borrow_mut().row_locks.split_off(keep);
        for tag in list {
            if let Some(l) = self.row_locks.get_mut(&tag) {
                if let Some(i) = l.iter().rposition(|h| h.by == txn.oxid()) {
                    l.remove(i);
                }
                if l.is_empty() {
                    self.row_locks.remove(&tag);
                }
            }
        }
    }

    /// The transaction has to wait for another one
    fn wait_for(&self, txn: &Txn, holder: Oxid) {
        *txn.wait_on.borrow_mut() = Some(Wait::Txn(holder));
    }

    /// It waits for a row, behind those who came first
    fn wait_for_row(&self, txn: &Txn, tree: TreeId, key: &Key, holder: Oxid, want: LockStrength) {
        *txn.wait_on.borrow_mut() = Some(Wait::Row(LockTag(tree, key.clone()), holder, want));
    }

    fn wait_in_queue(&self, txn: &Txn, tree: TreeId, key: &Key, first: Oxid) {
        *txn.wait_on.borrow_mut() = Some(Wait::Queue(LockTag(tree, key.clone()), first));
    }

    /// The sessions in the way of what one waits for; none: it can go on
    fn blockers(&mut self, pid: i32, w: &Wait) -> Vec<Blocker> {
        let on = match w {
            Wait::Lock(target, mode) => return self.locks.blockers(pid, *target, *mode),
            Wait::Txn(x) => (self.xstate(*x) == XState::InProgress).then_some(x),
            Wait::Queue(tag, x) => (self.xstate(*x) == XState::InProgress && self.queues.get(tag).is_some_and(|q| q.contains(x))).then_some(x),
            Wait::Row(tag, x, want) => {
                let still = self.xstate(*x) == XState::InProgress
                    && (self.row_locks.get(tag).is_some_and(|l| l.iter().any(|h| h.by == *x && h.strength.conflicts(*want))) || matches!(self.bt.get(tag.0, &tag.1), Ok(Some(t)) if t.hdr.xact == *x));
                still.then_some(x)
            }
        };
        on.and_then(|x| self.owners.get(x)).map(|p| Blocker { pid: *p, ahead: false }).into_iter().collect()
    }

    /// DeadLockCheck(): a circle of sessions that wait for each other, from
    /// `pid` back to it; `hard`: not counting those who are only ahead in a
    /// queue
    fn circle(&mut self, pid: i32, hard: bool) -> Option<Vec<(i32, Blocker)>> {
        let mut seen = BTreeSet::new();
        let mut path: Vec<(i32, Blocker)> = Vec::new();
        fn go(g: &mut Inner, at: i32, start: i32, hard: bool, seen: &mut BTreeSet<i32>, path: &mut Vec<(i32, Blocker)>) -> bool {
            let Some(w) = g.waits.get(&at).cloned() else { return false };
            for b in g.blockers(at, &w).into_iter().filter(|b| !hard || !b.ahead) {
                path.push((at, b));
                if b.pid == start || (seen.insert(b.pid) && go(g, b.pid, start, hard, seen, path)) {
                    return true;
                }
                path.pop();
            }
            false
        }
        go(self, pid, pid, hard, &mut seen, &mut path).then_some(path)
    }

    /// Fail if the session's wait can never end. If only the order of a
    /// queue is in the way, change that.
    fn check_deadlock(&mut self, pid: i32) -> PgResult<()> {
        if let Some(c) = self.circle(pid, true) {
            let chain: Vec<String> = c.iter().map(|(p, b)| format!("Process {p} waits for process {}.", b.pid)).collect();
            return Err(PgError::new("40P01", "deadlock detected").with_detail(chain.join("\n")).with_hint("See server log for query details."));
        }
        for _ in 0..100 {
            let Some(c) = self.circle(pid, false) else { return Ok(()) };
            let Some((p, b)) = c.into_iter().rfind(|(_, b)| b.ahead) else { return Ok(()) };
            let Some(Wait::Lock(target, _)) = self.waits.get(&p).cloned() else { return Ok(()) };
            self.locks.overtake(p, b.pid, target);
        }
        Ok(())
    }

    /// Get a table lock, or say what to wait for
    fn lock_table(&mut self, txn: &Txn, table: TreeId, mode: LockMode) -> PgResult<()> {
        if txn.tables.borrow().get(&table).is_some_and(|m| m & mode.bit() != 0) {
            return Ok(());
        }
        self.take_lock(txn, LockTarget::Table(table), mode, false)?;
        *txn.tables.borrow_mut().entry(table).or_default() |= mode.bit();
        Ok(())
    }

    fn take_lock(&mut self, txn: &Txn, target: LockTarget, mode: LockMode, session: bool) -> PgResult<()> {
        if !self.locks.blockers(txn.pid, target, mode).is_empty() {
            *txn.wait_on.borrow_mut() = Some(Wait::Lock(target, mode));
            return Err(PgError::new(WAIT_SQLSTATE, "waiting for a lock"));
        }
        if txn.queued_lock.get() == Some(target) {
            txn.queued_lock.set(None);
            self.locks.leave(txn.pid, target);
        }
        self.locks.grant(txn.pid, target, mode, session);
        if session {
            txn.session_locks.borrow_mut().push((target, mode));
        } else {
            txn.done.borrow_mut().locks.push((target, mode));
        }
        Ok(())
    }

    /// Release the table and advisory locks taken after the first `keep`
    fn release_locks(&mut self, txn: &Txn, keep: usize) {
        let list = txn.done.borrow_mut().locks.split_off(keep);
        if list.is_empty() {
            return;
        }
        for (target, mode) in list.into_iter().rev() {
            self.locks.release(txn.pid, target, mode, false);
        }
        let mut tables = txn.tables.borrow_mut();
        tables.clear();
        for (t, m) in &txn.done.borrow().locks {
            if let LockTarget::Table(t) = t {
                *tables.entry(*t).or_default() |= m.bit();
            }
        }
    }

    /// Who has waited longer for this row, if the transaction has waited
    /// too. One that has a lock on the row already goes first
    fn ahead(&self, txn: &Txn, tree: TreeId, key: &Key) -> Option<Oxid> {
        if self.queues.is_empty() || txn.queued.borrow().is_none() {
            return None;
        }
        let tag = LockTag(tree, key.clone());
        let q = self.queues.get(&tag)?;
        let me = q.iter().position(|x| *x == txn.oxid())?;
        if self.row_locks.get(&tag).is_some_and(|l| l.iter().any(|h| h.by == txn.oxid())) {
            return None;
        }
        q[..me].iter().copied().find(|x| self.xstate(*x) == XState::InProgress)
    }

    fn enter_queue(&mut self, txn: &Txn, tag: &LockTag) {
        if txn.queued.borrow().as_ref() != Some(tag) || txn.queued_lock.get().is_some() {
            self.leave_queue(txn);
            self.queues.entry(tag.clone()).or_default().push(txn.oxid());
            *txn.queued.borrow_mut() = Some(tag.clone());
        }
    }

    fn leave_queue(&mut self, txn: &Txn) {
        if let Some(t) = txn.queued_lock.take() {
            self.locks.leave(txn.pid, t);
        }
        if let Some(tag) = txn.queued.borrow_mut().take()
            && let Some(q) = self.queues.get_mut(&tag)
        {
            q.retain(|x| *x != txn.oxid());
            if q.is_empty() {
                self.queues.remove(&tag);
            }
        }
    }

    fn busy(&self, txn: &Txn, holder: Oxid) -> PgError {
        self.wait_for(txn, holder);
        PgError::new(WAIT_SQLSTATE, "row is locked by another transaction")
    }

    /// Drop the transaction's locks.
    fn release(&mut self, txn: &Txn) {
        self.leave_queue(txn);
        self.release_row_locks(txn, 0);
        self.release_locks(txn, 0);
        txn.done.borrow_mut().wrote.clear();
    }

    fn finish_abort(&mut self, txn: &Txn) -> PgResult<()> {
        self.end_tracking(txn, false);
        self.release(txn);
        let entries = std::mem::take(&mut txn.done.borrow_mut().undo);
        self.rollback_entries(entries)?;
        let list = std::mem::take(&mut txn.done.borrow_mut().created);
        for t in list {
            for (_, p) in self.drop_trees(t) {
                space::remove(&p);
            }
        }
        txn.done.borrow_mut().ops = OpLog::default();
        txn.done.borrow_mut().dropped.clear();
        self.xacts.insert(txn.oxid(), XState::Aborted);
        self.active.remove(&txn.oxid());
        self.owners.remove(&txn.oxid());
        self.trim();
        // nothing references the aborted oxid any more
        self.xacts.remove(&txn.oxid());
        Ok(())
    }
}

impl Storage {
    /// Open (or initialize) a data directory; `None` keeps everything in memory.
    pub fn open(dir: Option<&Path>, opts: Options) -> PgResult<Storage> {
        if let Some(d) = dir {
            crate::spill::set_directory(d);
        }
        let mut inner = Inner {
            bt: Btrees::new(dir.map(|d| d.to_path_buf())),
            xacts: HashMap::default(),
            active: BTreeMap::new(),
            next_oxid: 1,
            first_oxid: 1,
            undone: BTreeSet::new(),
            last_csn: 0,
            undo: Undo::new(),
            crowded: 0,
            purge: VecDeque::new(),
            waits: HashMap::default(),
            owners: HashMap::default(),
            wal: None,
            synced: Default::default(),
            committing: VecDeque::new(),
            lost: BTreeSet::new(),
            seqs: BTreeMap::new(),
            seq_state: BTreeMap::new(),
            next_oid: FIRST_NORMAL_OID,
            pending_drops: vec![],
            dead_files: vec![],
            chkp: 0,
            wal_no: 0,
            maps: BTreeMap::new(),
            dir: dir.map(|d| d.to_path_buf()),
            opts,
            commits_since_prune: 0,
            last_write: HashMap::default(),
            ddl_change: HashMap::default(),
            locks: Locks::default(),
            row_locks: BTreeMap::new(),
            queues: BTreeMap::new(), predicates: Default::default(),
        };
        match dir {
            None => inner.bt.create_tree(CATALOG_TREE)?,
            Some(d) => {
                fs::create_dir_all(d.join("trees")).map_err(io_err)?;
                fs::create_dir_all(d.join("wal")).map_err(io_err)?;
                if d.join("control").exists() {
                    recover(&mut inner, d)?;
                } else {
                    inner.bt.create_tree(CATALOG_TREE)?;
                }
            }
        }
        // (a directory that an older version made has no large objects)
        let missing: Vec<TreeId> = [LARGE_OBJECTS, LARGE_PAGES].into_iter().filter(|t| !inner.bt.has_tree(*t)).collect();
        let fresh = inner.chkp == 0 || !missing.is_empty();
        missing.into_iter().try_for_each(|t| inner.bt.create_tree(t))?;
        inner.first_oxid = inner.next_oxid.max(4);
        let s = Storage { inner: RwLock::new(inner), cv: Signal::default(), checkpointing: Default::default(), sizes: Default::default(), notifications: Default::default() };
        if fresh {
            s.checkpoint()?;
        }
        Ok(s)
    }

    /// Have the storage alone. (Nobody may ask for it twice, or for this
    /// while he shares it)
    fn lock(&self) -> RwLockWriteGuard<'_, Inner> {
        self.inner.write().unwrap_or_else(|p| p.into_inner())
    }

    /// Read it together with others
    fn share(&self) -> RwLockReadGuard<'_, Inner> {
        self.inner.read().unwrap_or_else(|p| p.into_inner())
    }

    /// Look at the trees together with others, or alone if a page has to be
    /// loaded for it: then `f` starts again. It gets the last commit, too
    fn look<T>(&self, f: impl Fn(&mut dyn Walk, Versions, Csn) -> PgResult<T>) -> PgResult<T> {
        {
            let g = self.share();
            match f(&mut Shared(&g.bt), g.versions(), g.last_csn) {
                Err(e) if btree::is_absent(&e) => {}
                r => {
                    undo::check()?;
                    return r;
                }
            }
        }
        let mut g = self.lock();
        let _ = g.room();
        let last = g.last_csn;
        let (bt, v) = g.split();
        let r = f(bt, v, last);
        undo::check()?;
        r
    }

    /// The same for what a transaction reads of a tree. `f` adds the
    /// transactions whose versions it passed over to the set, if there is
    /// one; `what` says what it has read
    fn read<'k, T>(&self, txn: &Txn, tree: TreeId, what: impl FnOnce(&T) -> Read<'k>, f: impl Fn(&mut dyn Walk, Versions, Option<&mut BTreeSet<Oxid>>) -> PgResult<T>) -> PgResult<T> {
        let there = |bt: &Btrees| if bt.has_tree(tree) { Ok(()) } else { Err(PgError::new("XX000", format!("storage tree {tree} does not exist"))) };
        if !matches!(txn.serial.get(), Serial::Tracked(_)) {
            return self.look(|bt, v, _| {
                there(bt.here())?;
                f(bt, v, None)
            });
        }
        // (what is read has to be noted)
        let mut g = self.lock();
        let _ = g.room();
        there(&g.bt)?;
        let Some(id) = g.tracked(txn, tree) else {
            let (bt, v) = g.split();
            let r = f(bt, v, None);
            undo::check()?;
            return r;
        };
        let mut passed = BTreeSet::new();
        let (bt, v) = g.split();
        let r = f(bt, v, Some(&mut passed));
        undo::check()?;
        let r = r?;
        g.has_read(id, tree, what(&r), passed)?;
        Ok(r)
    }

    pub fn is_persistent(&self) -> bool {
        self.share().dir.is_some()
    }

    /// The data directory, if there is one
    pub fn directory(&self) -> Option<PathBuf> {
        self.share().dir.clone()
    }

    pub fn stats(&self) -> Stats {
        let g = self.share();
        Stats {
            checkpoint: g.chkp,
            pages_in_memory: g.bt.page_count(),
            pages_loaded: g.bt.loads,
            undo_records: g.undo.len(),
            last_csn: g.last_csn,
            checkpoints: CHECKPOINTS.load(std::sync::atomic::Ordering::Relaxed),
            wal_records: wal::WRITTEN[0].load(std::sync::atomic::Ordering::Relaxed),
            wal_bytes: wal::WRITTEN[1].load(std::sync::atomic::Ordering::Relaxed),
        }
    }

    // ------------------------------------------------------------------
    // Transactions
    // ------------------------------------------------------------------

    pub fn begin(&self) -> Txn {
        self.begin_for(0)
    }

    /// Begin a transaction on behalf of a session, so that blocking_pids()
    /// can name it.
    pub fn begin_for(&self, pid: i32) -> Txn {
        let mut g = self.lock();
        let oxid = g.next_oxid;
        g.next_oxid += 1;
        let snapshot = g.last_csn;
        let session = if pid == 0 { -(oxid as i32) } else { pid };
        g.owners.insert(oxid, session);
        g.xacts.insert(oxid, XState::InProgress);
        g.active.insert(oxid, snapshot);
        Txn::new(oxid, snapshot, session)
    }

    /// The sessions that the given session is waiting for, if it is blocked
    pub fn blocking_pids(&self, pid: i32) -> Vec<i32> {
        let mut g = self.lock();
        let w = g.waits.get(&pid).cloned();
        let mut out: Vec<i32> = w.map(|w| g.blockers(pid, &w)).unwrap_or_default().into_iter().map(|b| b.pid).collect();
        out.sort();
        out
    }

    /// GetSafeSnapshotBlockingPids()
    pub fn safe_snapshot_blockers(&self, pid: i32) -> Vec<i32> {
        self.lock().predicates.safe_snapshot_blockers(pid)
    }

    /// Take a new snapshot: at read committed, for the next statement or
    /// to run one again
    pub fn refresh(&self, txn: &Txn) {
        let mut g = self.lock();
        txn.snapshot.set(g.last_csn);
        txn.met_newer.set(false);
        // (what is open for reading goes on with its own)
        let oldest = txn.done.borrow().large.oldest().map_or(txn.snapshot.get(), |c| c.min(txn.snapshot.get()));
        g.active.insert(txn.oxid(), oldest);
    }

    /// GetSerializableTransactionSnapshot(): the first snapshot of a
    /// serializable transaction. One that is READ ONLY and DEFERRABLE waits
    /// until it can have a safe one. `from`: the transaction whose snapshot
    /// it has imported
    pub fn begin_serializable(&self, txn: &Txn, read_only: bool, deferrable: bool, from: Option<Oxid>) -> PgResult<()> {
        if txn.serial.get() != Serial::No {
            return Ok(());
        }
        let mut g = self.lock();
        if let Some(x) = from {
            let Some((at, ro)) = g.predicates.snapshot_of(x) else {
                return Err(PgError::new(crate::error::code::FEATURE_NOT_SUPPORTED, "a serializable transaction cannot import a snapshot from a non-serializable transaction"));
            };
            if ro && !read_only {
                return Err(PgError::new(crate::error::code::FEATURE_NOT_SUPPORTED, "a non-read-only serializable transaction cannot import a snapshot from a read-only transaction"));
            }
            if read_only && deferrable {
                return Err(PgError::new(crate::error::code::FEATURE_NOT_SUPPORTED, "a snapshot-importing transaction must not be READ ONLY DEFERRABLE"));
            }
            txn.serial.set(g.predicates.begin(txn.oxid(), txn.pid, read_only, Some(at)).map_or(Serial::Safe, Serial::Tracked));
            return Ok(());
        }
        loop {
            let snap = g.last_csn;
            txn.snapshot.set(snap);
            g.active.insert(txn.oxid(), snap);
            let Some(id) = g.predicates.begin(txn.oxid(), txn.pid, read_only, None) else {
                txn.serial.set(Serial::Safe);
                return Ok(());
            };
            txn.serial.set(Serial::Tracked(id));
            if !(read_only && deferrable) {
                return Ok(());
            }
            // GetSafeSnapshot()
            let safe = loop {
                if let Some(safe) = g.predicates.wait_safe(id) {
                    break safe;
                }
                let seen = self.cv.now();
                drop(g);
                self.cv.wait(seen, std::time::Duration::from_millis(50));
                g = self.lock();
                crate::interrupt::check_for_interrupts_locked()?;
            };
            g.predicates.release(id, false);
            txn.serial.set(Serial::Safe);
            if safe {
                return Ok(());
            }
        }
    }

    /// The reads of temporary tables are not followed: nobody else writes
    /// them
    pub fn exempt(&self, txn: &Txn, trees: impl Iterator<Item = TreeId>) {
        if let Serial::Tracked(_) = txn.serial.get() {
            txn.exempt.borrow_mut().extend(trees);
        }
    }

    /// Run something that reads or changes whole tables without looking at
    /// their rows, as others see it
    pub fn untracked<T>(&self, txn: &Txn, f: impl FnOnce() -> T) -> T {
        let s = txn.serial.replace(Serial::No);
        let r = f();
        txn.serial.set(s);
        r
    }

    /// CheckTableForSerializableConflictIn(): the table is emptied or goes
    pub fn conflict_with_readers(&self, txn: &Txn, tree: TreeId) -> PgResult<()> {
        self.lock().will_write(txn, tree, None, None)
    }

    /// TransferPredicateLocksToHeapRelation()
    pub fn transfer_predicate_locks(&self, from: TreeId, to: TreeId) {
        self.lock().predicates.transfer(from, to);
    }

    pub fn list_predicate_locks(&self) -> Vec<predicate::Shown> {
        self.lock().predicates.list()
    }

    /// Look at what is committed now, whatever the transaction's snapshot is
    pub fn with_newest<T>(&self, txn: &Txn, f: impl FnOnce() -> PgResult<T>) -> PgResult<T> {
        let before = txn.snapshot.get();
        let now = self.lock().last_csn;
        txn.snapshot.set(now);
        let r = f();
        txn.snapshot.set(before);
        r
    }

    /// The snapshot of the running statement, and from where on it does not
    /// see the transaction's own changes (GetActiveSnapshot())
    pub fn active_snapshot(&self, txn: &Txn) -> (u64, u64) {
        (txn.snapshot.get(), txn.hide.get().min(txn.started.get()))
    }

    /// Look with such a snapshot; None: at everything that is committed now,
    /// and that the transaction itself has done
    pub fn as_of<T>(&self, txn: &Txn, at: Option<(u64, u64)>, f: impl FnOnce() -> PgResult<T>) -> PgResult<T> {
        let (csn, hide) = at.unwrap_or_else(|| (self.share().last_csn, UndoLoc::MAX));
        let before = (txn.snapshot.replace(csn), txn.hide.replace(hide));
        let r = f();
        txn.snapshot.set(before.0);
        txn.hide.set(before.1);
        r
    }

    /// Did a duplicate key come from a row that the statement cannot see?
    pub fn met_newer(&self, txn: &Txn) -> bool {
        txn.met_newer.get()
    }

    /// SET TRANSACTION SNAPSHOT: take the snapshot of transaction
    /// `exporter`, which must still be running (so the undo it needs is
    /// kept); false if it is not
    pub fn import_snapshot(&self, txn: &Txn, exporter: Oxid, csn: Csn) -> bool {
        let mut g = self.lock();
        if g.active.get(&exporter) != Some(&csn) {
            return false;
        }
        txn.snapshot.set(csn);
        g.active.insert(txn.oxid(), csn);
        true
    }

    /// Until [`Storage::show_changes`], the transaction does not see what
    /// it changes: a statement with several parts, all of which see the
    /// state before it (CommandCounterIncrement() comes after it)
    pub fn hide_changes(&self, txn: &Txn) {
        let undo = &self.lock().undo;
        txn.hide.set(undo.end());
    }

    /// The running statement does not see what it writes from here on.
    /// Returns what [`Storage::hide_as_before`] needs
    pub fn hide_from_here(&self, txn: &Txn) -> u64 {
        let undo = &self.lock().undo;
        let before = txn.hide.get();
        txn.hide.set(before.min(undo.end()));
        before
    }

    pub fn hidden(&self, txn: &Txn) -> u64 {
        txn.hide.get()
    }

    pub fn hide_as_before(&self, txn: &Txn, hide: u64) {
        txn.hide.set(hide);
    }

    pub fn show_changes(&self, txn: &Txn) {
        txn.hide.set(UndoLoc::MAX);
    }

    /// A statement of the client starts
    pub fn begin_statement(&self, txn: &Txn) {
        txn.session_locks.borrow_mut().clear();
        self.enter_statement(txn);
        txn.called.borrow_mut().clear();
    }

    /// Was the row changed by a function that the running statement called?
    pub fn called_change(&self, txn: &Txn, tree: TreeId, key: &[crate::types::Datum]) -> PgResult<bool> {
        let called = txn.called.borrow();
        if called.is_empty() {
            return Ok(false);
        }
        let t = self.look(|bt, _, _| bt.get(tree, key))?;
        Ok(t.is_some_and(|t| t.hdr.xact == txn.oxid() && t.hdr.undo >= txn.started.get() && called.iter().any(|(a, b)| (*a..*b).contains(&t.hdr.undo))))
    }

    /// A statement starts: it sees all the transaction has done so far. It
    /// may be one of a function that another statement calls; what this
    /// returns is for [`Storage::leave_statement`]
    pub fn enter_statement(&self, txn: &Txn) -> Caller {
        let g = self.share();
        let head = g.undo.end();
        let caller = Caller { from: head, hide: txn.hide.get(), started: txn.started.get(), changes: txn.done.borrow().undo.len() };
        txn.started.set(head);
        txn.hide.set(UndoLoc::MAX);
        caller
    }

    /// The next statement of a volatile function: it sees what those before
    /// it did, the functions they called included
    /// (CommandCounterIncrement)
    pub fn next_statement(&self, txn: &Txn) {
        let g = self.share();
        txn.started.set(g.undo.end());
        txn.hide.set(UndoLoc::MAX);
    }

    /// Does the transaction see everything it has changed?
    pub fn sees_all(&self, txn: &Txn) -> bool {
        txn.hide.get() == UndoLoc::MAX
    }

    /// The statement of a function has ended. The one that calls the
    /// function does not see what it changed
    pub fn leave_statement(&self, txn: &Txn, c: Caller) {
        let wrote = txn.done.borrow().undo.len() != c.changes;
        if wrote {
            let g = self.share();
            txn.called.borrow_mut().push((c.from, g.undo.end()));
        }
        txn.started.set(c.started);
        txn.hide.set(if wrote { c.hide.min(c.started) } else { c.hide });
    }

    /// Run with everything visible that the transaction has changed
    pub fn with_changes<T>(&self, txn: &Txn, f: impl FnOnce() -> T) -> T {
        let hide = txn.hide.replace(UndoLoc::MAX);
        let r = f();
        txn.hide.set(hide);
        r
    }

    /// Was this tuple changed since hide_changes()? With its latest row,
    /// unless it was deleted
    pub fn hidden_change(&self, txn: &Txn, tree: TreeId, key: &[crate::types::Datum]) -> PgResult<Option<Option<Row>>> {
        if txn.hide.get() == UndoLoc::MAX {
            return Ok(None);
        }
        self.look(|bt, _, _| {
            let t = bt.get(tree, key)?.filter(|t| t.hdr.xact == txn.oxid() && t.hdr.undo >= txn.hide.get());
            let mut r = t.map(|t| (!t.hdr.deleted).then_some(t.row));
            if let Some(Some(r)) = &mut r {
                toast::whole(bt, tree, key, r, None)?;
            }
            Ok(r)
        })
    }

    /// Has a transaction that the snapshot does not show changed this tuple?
    pub fn newer_than_seen(&self, txn: &Txn, tree: TreeId, key: &[crate::types::Datum]) -> PgResult<bool> {
        self.look(|bt, v, _| {
            let Some(t) = bt.get(tree, key)? else { return Ok(false) };
            Ok(t.hdr.xact != txn.oxid() && matches!(v.xstate(t.hdr.xact), XState::Committed(c) if c > txn.snapshot.get()))
        })
    }

    pub fn mark(&self, txn: &Txn) -> Mark {
        let mut d = txn.done.borrow_mut();
        Mark { large: d.large.mark(), wrote: d.wrote.len(), undo: d.undo.len(), ops: d.ops.len(), created: d.created.len(), dropped: d.dropped.len(), placed: d.placed.len(), locks: d.locks.len(), row_locks: d.row_locks.len(), notes: d.notes.len() }
    }

    /// Undo everything done after `m` (statement-level rollback).
    pub fn rollback_to(&self, txn: &Txn, m: Mark) -> PgResult<()> {
        let mut g = self.lock();
        let entries = txn.done.borrow_mut().undo.split_off(m.undo);
        g.rollback_entries(entries)?;
        let list = txn.done.borrow_mut().created.split_off(m.created);
        for t in list {
            for (_, p) in g.drop_trees(t) {
                space::remove(&p);
            }
        }
        txn.done.borrow_mut().ops.truncate(m.ops)?;
        txn.done.borrow_mut().notes.truncate(m.notes);
        txn.done.borrow_mut().large.rollback_to(m.large);
        txn.done.borrow_mut().dropped.truncate(m.dropped);
        txn.done.borrow_mut().placed.truncate(m.placed);
        g.release_row_locks(txn, m.row_locks);
        g.release_locks(txn, m.locks);
        if txn.done.borrow().wrote.len() != m.wrote {
            let still = txn.done.borrow().ops.trees(0)?;
            txn.done.borrow_mut().wrote.retain(|t| still.contains(t));
        }
        self.cv.notify_all();
        Ok(())
    }

    /// The same for a subtransaction (AtEOSubXact_LargeObject()): large
    /// objects that it opened are closed, but where it has read others to
    /// stays
    pub fn rollback_subxact(&self, txn: &Txn, m: Mark) -> PgResult<()> {
        let now = txn.done.borrow().large.now();
        self.rollback_to(txn, m)?;
        txn.done.borrow_mut().large.keep(now);
        Ok(())
    }

    /// pg_current_snapshot(): the transactions that run (without those that
    /// have changed nothing: all have a number here), and the next one
    pub fn running(&self, txn: &Txn) -> (Vec<Oxid>, Oxid) {
        let g = self.lock();
        let mut v: Vec<Oxid> = g.owners.keys().copied().filter(|x| *x != txn.oxid() || txn.known.get()).collect();
        v.sort_unstable();
        (v, g.next_oxid)
    }

    /// pg_xact_status(): None for one that is no longer known
    pub fn xact_status(&self, oxid: Oxid) -> Result<Option<&'static str>, ()> {
        let g = self.lock();
        if oxid >= g.next_oxid {
            return Err(());
        }
        Ok(if g.owners.contains_key(&oxid) {
            Some("in progress")
        } else if oxid < g.first_oxid {
            None
        } else if g.undone.contains(&oxid) {
            Some("aborted")
        } else {
            Some("committed")
        })
    }

    /// Undo what statements did that panicked on this thread: nobody else
    /// has their transactions
    pub fn abort_lost(&self) {
        for t in LOST.with(|l| std::mem::take(&mut *l.borrow_mut())) {
            let _ = self.abort(t);
        }
    }

    pub fn abort(&self, txn: Txn) -> PgResult<()> {
        txn.ended.set(true);
        let mut g = self.lock();
        // (only who knows its number can ask what became of it)
        if txn.known.get() {
            g.undone.insert(txn.oxid());
        }
        let r = g.finish_abort(&txn);
        drop(g);
        self.cv.notify_all();
        self.purge_all();
        r
    }

    /// Commit: assign a CSN, write the WAL group and make it durable.
    /// The transaction has done nothing that others could see or wait for
    pub fn untouched(&self, txn: &Txn) -> bool {
        if txn.known.get() {
            return false;
        }
        let d = txn.done.borrow();
        d.ops.is_empty() && d.undo.is_empty() && d.created.is_empty() && d.dropped.is_empty() && d.ddl.is_empty() && d.row_locks.is_empty() && d.notes.is_empty() && !d.locks.iter().any(|l| matches!(l.0, LockTarget::Advisory(..)))
    }

    /// Which committed state of `tree` the transaction sees, if it has not
    /// changed the tree itself: two transactions with the same answer read
    /// the same rows. None: ask the tree
    pub fn version(&self, txn: &Txn, tree: TreeId) -> Option<Csn> {
        if txn.done.borrow().wrote.contains(&tree) {
            return None;
        }
        let last = self.share().last_write.get(&tree).copied().unwrap_or(0);
        (last <= txn.snapshot.get()).then_some(last)
    }

    /// The csn of the last commit that wrote to a tree
    pub fn last_written(&self, tree: TreeId) -> Csn {
        self.share().last_write.get(&tree).copied().unwrap_or(0)
    }

    /// That, and how many pages with rows a tree has
    pub fn leaves(&self, tree: TreeId) -> (Csn, usize) {
        let n = self.look(|bt, _, _| if bt.here().has_tree(tree) { bt.leaves(tree, None).map(|l| l.1) } else { Ok(0) }).unwrap_or(0);
        (self.last_written(tree), n)
    }

    /// Would commit() fail because of concurrent DDL, with what the
    /// transaction has written since `m`? Once a table is written, DDL on
    /// it waits, so the answer stays true for these writes
    pub fn commit_conflicts(&self, txn: &Txn, m: &Mark) -> bool {
        // (what cannot be read is an error then)
        self.lock().commit_conflicts(txn, m.ops).unwrap_or(false)
    }

    /// What the transaction has asked for of LISTEN and NOTIFY
    pub fn notes(&self, txn: &Txn, f: impl FnOnce(&mut crate::notify::Pending) -> PgResult<()>) -> PgResult<()> {
        f(&mut txn.done.borrow_mut().notes)
    }

    pub fn commit(&self, txn: Txn) -> PgResult<()> {
        txn.ended.set(true);
        let mut g = self.lock();
        if let Serial::Tracked(id) = txn.serial.get()
            && let Err(e) = g.predicates.before_commit(id)
        {
            let _ = g.finish_abort(&txn);
            self.cv.notify_all();
            return Err(e);
        }
        let notes = std::mem::take(&mut txn.done.borrow_mut().notes);
        // (the others get the messages in the order of the commits)
        let notes = match (!notes.is_empty()).then(|| self.notifications.commit(txn.pid, notes)).transpose() {
            Ok(n) => n,
            Err(e) => {
                let _ = g.finish_abort(&txn);
                self.cv.notify_all();
                return Err(e);
            }
        };
        if txn.done.borrow().ops.is_empty() {
            // read-only: nothing to log
            g.release(&txn);
            g.end_tracking(&txn, true);
            g.xacts.remove(&txn.oxid());
            g.active.remove(&txn.oxid());
            g.owners.remove(&txn.oxid());
            g.trim();
            if let Some(n) = notes {
                n.done(txn.pid);
            }
            drop(g);
            self.cv.notify_all();
            self.purge_all();
            return Ok(());
        }
        // Index builds and writers of the same table must not overlap: the
        // builder would miss the writer's rows, or the writer would skip the
        // new index. Whoever commits second retries (optimistic DDL locking).
        let written = txn.done.borrow().ops.trees(0);
        let conflicts = g.commit_conflicts(&txn, 0);
        let (written, conflicts) = match written.and_then(|w| Ok((w, conflicts?))) {
            Ok(x) => x,
            Err(e) => {
                let _ = g.finish_abort(&txn);
                self.cv.notify_all();
                return Err(e);
            }
        };
        if conflicts {
            let _ = g.finish_abort(&txn);
            self.cv.notify_all();
            return Err(serialization_failure().with_detail("A concurrent transaction changed the indexes of a table this transaction wrote, or wrote a table whose indexes this transaction changed."));
        }
        let csn = g.committing.back().map_or(g.last_csn, |c| c.csn) + 1;
        let ops = std::mem::take(&mut txn.done.borrow_mut().ops);
        let mut end = 0;
        let mut file = None;
        let Inner { wal, synced, .. } = &mut *g;
        if let Some(w) = wal {
            if let Err(e) = w.commit(txn.oxid(), csn, &ops) {
                let _ = g.finish_abort(&txn);
                self.cv.notify_all();
                return Err(e);
            }
            w.written(synced);
            end = w.end();
            file = w.sync.then(|| w.file());
        }
        if txn.serial.get() != Serial::No {
            g.predicates.forget_snapshot(txn.oxid());
        }
        let serial = if let Serial::Tracked(id) = txn.serial.replace(Serial::No) { Some(id) } else { None };
        let (ddl, dropped) = {
            let mut d = txn.done.borrow_mut();
            (std::mem::take(&mut d.ddl).into_iter().collect(), std::mem::take(&mut d.dropped))
        };
        // XLogSetAsyncXactLSN(): sync_log() brings it to the disk. Not if one
        // before it waits for that, or what it has dropped goes; and not
        // after a failure, which only a checkpoint heals
        if txn.relaxed.get() && g.committing.is_empty() && Vec::is_empty(&ddl) && dropped.is_empty() && !g.synced.has_failed() {
            file = None;
        }
        g.committing.push_back(Committing { end, csn, oxid: txn.oxid(), serial, written, ddl, dropped });
        if let Some(file) = file {
            let synced = g.synced.clone();
            let r = if notes.is_some() {
                // (the queue of the messages is locked: nobody may wait for
                // it who has the storage)
                synced.wait(&file, end)
            } else {
                drop(g);
                let r = synced.wait(&file, end);
                g = self.lock();
                r
            };
            let lost = g.lost.remove(&txn.oxid());
            let r = match r {
                _ if lost => Err(PgError::new("58030", "could not write to WAL")),
                // (another one may have done the rest for this one, too)
                Err(e) if g.committing.iter().any(|c| c.oxid == txn.oxid()) => Err(e),
                Err(_) => Ok(()),
                Ok(end) => {
                    g.finish_commits(end);
                    Ok(())
                }
            };
            if let Err(e) = r {
                g.committing.retain(|c| c.oxid != txn.oxid());
                if let Some(id) = serial {
                    g.predicates.release(id, false);
                }
                let _ = g.finish_abort(&txn);
                self.cv.notify_all();
                return Err(e);
            }
        } else {
            g.finish_commits(end);
        }
        txn.done.borrow_mut().undo = Runs::default();
        g.release(&txn);
        if let Some(n) = notes {
            n.done(txn.pid);
        }
        g.trim();
        self.cv.notify_all();
        let wal_big = g.wal.as_ref().is_some_and(|w| w.size > g.opts.checkpoint_wal_bytes);
        drop(g);
        let placed = std::mem::take(&mut txn.done.borrow_mut().placed);
        self.settle(&placed);
        self.purge_all();
        // (unless somebody is at it. The commit is one, whatever comes of
        // this)
        if wal_big
            && let Ok(_one) = self.checkpointing.try_lock()
            && let Err(e) = self.checkpoint_alone(&[])
        {
            eprintln!("LOG:  checkpoint failed: {}", e.message);
        }
        Ok(())
    }

    /// Clean up after the transactions that have ended, in steps, so that
    /// others can go on
    fn purge_all(&self) {
        while !self.share().purge.is_empty() && self.lock().purge(64) {
            std::thread::yield_now();
        }
    }

    /// XLogBackgroundFlush(): bring the commits to the disk that did not
    /// wait for it
    pub fn sync_log(&self) -> PgResult<()> {
        let (synced, file) = {
            let g = self.share();
            match g.wal.as_ref().filter(|w| w.sync) {
                Some(w) => (g.synced.clone(), w.file()),
                None => return Ok(()),
            }
        };
        match synced.behind() {
            Some(to) => synced.wait(&file, to).map(|_| ()),
            None => Ok(()),
        }
    }

    /// VACUUM FULL: fill the pages of these trees, and give the space that is
    /// left over back to the operating system. Others can go on meanwhile
    pub fn compact(&self, trees: &[TreeId]) -> PgResult<()> {
        for &tree in trees {
            let mut from = None;
            loop {
                crate::interrupt::check_for_interrupts()?;
                let mut g = self.lock();
                g.room()?;
                if !g.bt.has_tree(tree) {
                    break;
                }
                let horizon = g.horizon();
                let Inner { bt, xacts, undo, .. } = &mut *g;
                let v = Versions { xacts, undo };
                from = bt.pack(tree, from.as_ref(), &|t| v.dead(t, horizon))?;
                if from.is_none() {
                    break;
                }
            }
        }
        // the first one gets rid of the old pages, the next ones move what is
        // at the end of the files
        self.checkpoint()?;
        let size = |g: &Inner| trees.iter().filter_map(|t| g.bt.trees.get(t)).map(|t| t.file.nblocks as u64).sum::<u64>();
        loop {
            crate::interrupt::check_for_interrupts()?;
            let before = size(&self.share());
            self.checkpoint_of(trees)?;
            if size(&self.share()) >= before {
                return Ok(());
            }
        }
    }

    /// The statement has ended: it does not wait for a row or a lock any
    /// more
    pub fn end_statement(&self, txn: &Txn) {
        if txn.queued.borrow().is_some() || txn.queued_lock.get().is_some() {
            self.lock().leave_queue(txn);
            self.cv.notify_all();
        }
    }

    /// lock_timeout, in milliseconds (0: none), and deadlock_timeout
    pub fn set_lock_timeout(&self, txn: &Txn, ms: u64, patience: u64) {
        txn.patience.set(patience);
        txn.lock_timeout.set(ms);
    }

    /// Block until what stopped us may be gone.
    pub fn wait(&self, txn: &Txn) -> PgResult<()> {
        let Some(w) = txn.wait_on.take() else { return Ok(()) };
        let mut g = self.lock();
        match &w {
            Wait::Row(tag, ..) | Wait::Queue(tag, _) => g.enter_queue(txn, tag),
            Wait::Txn(..) => g.leave_queue(txn),
            Wait::Lock(target, mode) => {
                if txn.queued_lock.get() != Some(*target) {
                    g.leave_queue(txn);
                }
                g.locks.enter(txn.pid, *target, *mode);
                txn.queued_lock.set(Some(*target));
            }
        }
        let start = std::time::Instant::now();
        let limit = txn.lock_timeout.get();
        g.waits.insert(txn.pid, w.clone());
        let mut r = g.check_deadlock(txn.pid);
        self.cv.notify_all();
        let mut rounds = 0;
        let mut asked = false;
        while r.is_ok() && !g.blockers(txn.pid, &w).is_empty() {
            // no other session can go on while this one waits
            if cfg!(target_family = "wasm") {
                r = Err(PgError::new("55P03", "could not obtain lock").with_detail("Another session holds it, and there are no threads here to wait for it."));
                break;
            }
            // DS_BLOCKED_BY_AUTOVACUUM
            if !asked && start.elapsed().as_millis() as u64 >= txn.patience.get() {
                asked = true;
                g.blockers(txn.pid, &w).iter().for_each(|b| crate::interrupt::give_way(b.pid));
            }
            // wake up now and then to see a cancellation
            let mut pause = 50;
            if limit > 0 {
                let left = limit.saturating_sub(start.elapsed().as_millis() as u64);
                if left == 0 {
                    r = Err(PgError::new("55P03", "canceling statement due to lock timeout"));
                    break;
                }
                pause = pause.min(left);
            }
            let seen = self.cv.now();
            drop(g);
            self.cv.wait(seen, std::time::Duration::from_millis(pause));
            g = self.lock();
            r = crate::interrupt::check_for_interrupts_locked();
            rounds += 1;
            if r.is_ok() && rounds % 20 == 0 {
                r = g.check_deadlock(txn.pid);
            }
        }
        g.waits.remove(&txn.pid);
        if r.is_err() {
            g.leave_queue(txn);
            self.cv.notify_all();
        }
        r
    }

    /// Lock a table until the transaction ends: an error says to wait
    pub fn lock_table(&self, txn: &Txn, table: TreeId, mode: LockMode) -> PgResult<()> {
        if txn.tables.borrow().get(&table).is_some_and(|m| m & mode.bit() != 0) {
            return Ok(());
        }
        let mut g = self.lock();
        g.lock_table(txn, table, mode)?;
        // the table is not what the statement's snapshot says any more:
        // start over
        if txn.read_committed.get() && g.ddl_change.get(&table).is_some_and(|c| *c > txn.snapshot.get()) {
            txn.wait_on.take();
            return Err(PgError::new(WAIT_SQLSTATE, "the table changed before it was locked"));
        }
        Ok(())
    }

    /// The lock of a scan, unless the transaction has one on the table
    pub fn lock_for_read(&self, txn: &Txn, table: TreeId) -> PgResult<()> {
        if txn.tables.borrow().contains_key(&table) { Ok(()) } else { self.lock_table(txn, table, LockMode::AccessShare) }
    }

    /// The statement runs again: session-level locks it took are not undone
    /// with the rest
    pub fn undo_session_locks(&self, txn: &Txn) {
        let list = std::mem::take(&mut *txn.session_locks.borrow_mut());
        if !list.is_empty() {
            let mut g = self.lock();
            for (target, mode) in list {
                g.locks.release(txn.pid, target, mode, true);
            }
            self.cv.notify_all();
        }
    }

    /// LOCK TABLE, waiting here; did it wait?
    pub fn lock_table_now(&self, txn: &Txn, table: TreeId, mode: LockMode, nowait: bool) -> PgResult<Option<bool>> {
        let mut waited = false;
        loop {
            let r = self.lock().lock_table(txn, table, mode);
            match r {
                Ok(()) => return Ok(Some(waited)),
                Err(e) if e.sqlstate != WAIT_SQLSTATE => return Err(e),
                Err(_) if nowait => {
                    txn.wait_on.take();
                    return Ok(None);
                }
                Err(_) => self.wait(txn)?,
            }
            waited = true;
        }
    }

    /// pg_advisory_lock() and its relatives; false: it is not free, and we
    /// were not to wait
    pub fn lock_advisory(&self, txn: &Txn, target: LockTarget, shared: bool, session: bool, wait: bool) -> PgResult<bool> {
        let mode = if shared { LockMode::Share } else { LockMode::Exclusive };
        loop {
            let r = self.lock().take_lock(txn, target, mode, session);
            match r {
                Ok(()) => return Ok(true),
                Err(_) if wait => self.wait(txn)?,
                Err(_) => {
                    txn.wait_on.take();
                    return Ok(false);
                }
            }
        }
    }

    pub fn unlock_advisory(&self, txn: &Txn, target: LockTarget, shared: bool) -> bool {
        let mode = if shared { LockMode::Share } else { LockMode::Exclusive };
        let done = self.lock().locks.release(txn.pid, target, mode, true);
        self.cv.notify_all();
        done
    }

    /// pg_advisory_unlock_all()
    pub fn unlock_all(&self, txn: &Txn) {
        self.unlock_session(txn.pid);
    }

    /// The session gives back all its advisory locks, or ends
    pub fn unlock_session(&self, pid: i32) {
        self.lock().locks.release_session(pid);
        self.cv.notify_all();
    }

    pub fn list_locks(&self) -> Vec<LockInfo> {
        self.lock().locks.list()
    }

    // ------------------------------------------------------------------
    // Reads
    // ------------------------------------------------------------------

    /// All rows of a tree visible to the transaction, in key order.
    pub fn scan(&self, txn: &Txn, tree: TreeId) -> PgResult<Vec<(Key, Row)>> {
        self.read(txn, tree, |_| Read::Tree, |bt, v, mut passed| {
            let mut out: Vec<(Key, Row)> = Vec::new();
            bt.for_each(tree, &mut |t| {
                if let Some(p) = &mut passed {
                    v.passed(t, txn.own(), txn.snapshot.get(), p);
                }
                out.extend(v.read_version(t, txn.own(), txn.snapshot.get()).map(|r| (t.key.clone(), r)));
            })?;
            toast::whole_rows(bt, tree, out.iter_mut().map(|(k, r)| (&*k, r)))?;
            Ok(out)
        })
    }

    /// The first `n` tuples of a tree: their visible rows, and the last
    /// key if there may be more (see [`Storage::scan_after`]).
    /// (of the columns `keep`; the others are NULL)
    pub fn scan_first(&self, txn: &Txn, tree: TreeId, after: Option<Key>, n: usize, keep: Option<&[bool]>) -> PgResult<(Vec<Row>, Option<Key>)> {
        self.scan_piece(txn, tree, &KeyRange { lo: after.map(|k| (k, false)), ..Default::default() }, n, keep)
    }

    /// The same of a part of it
    pub fn scan_piece(&self, txn: &Txn, tree: TreeId, range: &KeyRange, n: usize, keep: Option<&[bool]>) -> PgResult<(Vec<Row>, Option<Key>)> {
        // (heap_beginscan() locks the relation)
        self.read(txn, tree, |_| Read::Tree, |bt, v, mut passed| {
            let (mut seen, mut out, mut last) = (0, Vec::with_capacity(n.min(1000)), None);
            // the rows with large values, and how much memory those take
            let (mut large, mut weight) = (vec![], 0);
            bt.for_each_range_while(tree, range, &mut |t| {
                seen += 1;
                if let Some(p) = &mut passed {
                    v.passed(t, txn.own(), txn.snapshot.get(), p);
                }
                if let Some(r) = v.version(t, txn.own(), txn.snapshot.get()) {
                    let w = toast::weight(&r, keep);
                    if w > 0 {
                        large.push((out.len(), t.key.clone()));
                        weight += w;
                    }
                    out.push(some_of(&r, keep));
                }
                let more = seen < n && weight < MOST_AT_ONCE;
                if !more {
                    last = Some(t.key.clone());
                }
                more
            })?;
            for (i, k) in large {
                toast::whole(bt, tree, &k, &mut out[i], None)?;
            }
            Ok((out, last))
        })
    }

    /// Divide a range among several readers: the key where the first piece
    /// of about so many pages ends (or the last one starts); see
    /// [`btree::Walk::piece`]
    pub fn piece(&self, tree: TreeId, range: &KeyRange, back: bool, leaves: usize) -> PgResult<Option<Key>> {
        self.look(|bt, _, _| if bt.here().has_tree(tree) { bt.piece(tree, range, back, leaves) } else { Ok(None) })
    }

    /// The least and the greatest value, not NULL, of the first column of a
    /// tree's keys, as they are now
    pub fn ends(&self, tree: TreeId) -> Option<(crate::types::Datum, crate::types::Datum)> {
        self.look(|bt, _, _| {
            if !bt.here().has_tree(tree) {
                return Ok(None);
            }
            let (mut first, mut last) = (None, None);
            bt.for_each_range_while(tree, &KeyRange::default(), &mut |t| {
                if !t.hdr.deleted {
                    first = t.key.first().cloned();
                }
                first.is_none()
            })?;
            bt.for_each_back(tree, &KeyRange::default(), true, &mut |t| {
                if !t.hdr.deleted {
                    last = t.key.first().cloned();
                }
                last.is_none()
            })?;
            Ok(first.zip(last))
        })
        .ok()?
    }

    /// How large a tree is: `measure` looks at each of its first rows and
    /// says in the end how many there are and what they measure. The answer
    /// is kept, and scaled by the number of leaves, until much has changed
    /// (not if `exact`)
    pub fn size(&self, tree: TreeId, exact: bool, measure: &mut dyn FnMut(Option<&Row>) -> (f64, f64)) -> Option<(f64, f64)> {
        const MOST: usize = 30000;
        // is it known, and still about right?
        let kept = |k: &Known, write: Csn, leaves: usize| {
            if k.leaves == leaves && (k.write == write || leaves >= 8) {
                return Some((k.rows, k.pages));
            }
            let share = leaves as f64 / k.leaves as f64;
            (k.leaves >= 16 && (0.8..1.25).contains(&share)).then_some((k.rows * share, k.pages * share))
        };
        if !exact {
            let g = self.share();
            if !g.bt.has_tree(tree) {
                return None;
            }
            let write = g.last_write.get(&tree).copied().unwrap_or(0);
            let known = self.sizes.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(k) = known.get(&tree) {
                if k.write == write {
                    return Some((k.rows, k.pages));
                }
                if let Ok((_, leaves)) = Shared(&g.bt).leaves(tree, None)
                    && let Some(size) = kept(k, write, leaves)
                {
                    return Some(size);
                }
            }
        }
        let mut g = self.lock();
        if !g.bt.has_tree(tree) {
            return None;
        }
        let write = g.last_write.get(&tree).copied().unwrap_or(0);
        let mut known = self.sizes.lock().unwrap_or_else(|p| p.into_inner());
        if !exact && let Some(k) = known.get(&tree).filter(|k| k.write == write) {
            return Some((k.rows, k.pages));
        }
        let leaves = g.bt.leaves(tree, None).ok()?.1;
        if !exact && let Some(size) = known.get(&tree).and_then(|k| kept(k, write, leaves)) {
            return Some(size);
        }
        let (mut n, mut last) = (0, None);
        g.bt.for_each_range_while(tree, &KeyRange::default(), &mut |t| {
            n += 1;
            if !t.hdr.deleted {
                measure(Some(&t.row));
            }
            if n == MOST {
                last = Some(t.key.clone());
            }
            n < MOST
        })
        .ok()?;
        let (rows, pages) = measure(None);
        let share = match last {
            Some(k) => leaves as f64 / g.bt.leaves(tree, Some(&k)).ok()?.0.max(1) as f64,
            None => 1.0,
        };
        let size = (rows * share, pages * share);
        known.insert(tree, Known { write, leaves, rows: size.0, pages: size.1 });
        Some(size)
    }

    /// Some rows of a range, at its start or (`back`) at its end, in that
    /// order; and the key to go on from if there may be more
    pub fn scan_some(&self, txn: &Txn, tree: TreeId, range: &KeyRange, back: bool, n: usize, keep: Option<&[bool]>) -> PgResult<(Vec<(Key, Row)>, Option<Key>)> {
        let near = crate::gist::by_distance(&range.search);
        let what = |(_, last): &(Vec<(Key, Row)>, Option<Key>)| {
            // as far as it went
            let mut part = range.clone();
            if let (Some(k), false) = (last, near) {
                *(if back { &mut part.lo } else { &mut part.hi }) = Some((k.clone(), true));
            }
            Read::Part(part)
        };
        self.read(txn, tree, what, |bt, v, mut passed| {
            let (mut seen, mut out, mut last, mut weight) = (0, Vec::new(), None, 0);
            let mut each = |t: &btree::LeafTuple| {
                seen += 1;
                if let Some(p) = &mut passed {
                    v.passed(t, txn.own(), txn.snapshot.get(), p);
                }
                if let Some(r) = v.version(t, txn.own(), txn.snapshot.get()) {
                    weight += toast::weight(&r, keep);
                    out.push((t.key.clone(), toast::without(&r, keep)));
                }
                let more = seen < n && weight < MOST_AT_ONCE;
                if !more {
                    last = Some(t.key.clone());
                }
                more
            };
            if near {
                bt.for_each_near(tree, range, &mut each)?;
            } else if back {
                bt.for_each_back(tree, range, false, &mut each)?;
            } else {
                bt.for_each_range_while(tree, range, &mut each)?;
            }
            toast::whole_rows(bt, tree, out.iter_mut().map(|(k, r)| (&*k, r)))?;
            Ok((out, last))
        })
    }

    /// Visible rows whose keys follow `key`.
    pub fn scan_after(&self, txn: &Txn, tree: TreeId, key: Key) -> PgResult<Vec<Row>> {
        let range = KeyRange { lo: Some((key, false)), ..Default::default() };
        Ok(self.scan_range(txn, tree, &range)?.into_iter().map(|(_, r)| r).collect())
    }

    /// Rows in a key range visible to the transaction, in key order.
    pub fn scan_range(&self, txn: &Txn, tree: TreeId, range: &codec::KeyRange) -> PgResult<Vec<(Key, Row)>> {
        self.scan_range_some(txn, tree, range, None)
    }

    /// The same; large values of other columns than `keep` can be NULL
    pub fn scan_range_some(&self, txn: &Txn, tree: TreeId, range: &codec::KeyRange, keep: Option<&[bool]>) -> PgResult<Vec<(Key, Row)>> {
        self.read(txn, tree, |_| Read::Range(range), |bt, v, mut passed| {
            let mut out: Vec<(Key, Row)> = Vec::new();
            bt.for_each_range(tree, range, &mut |t| {
                if let Some(p) = &mut passed {
                    v.passed(t, txn.own(), txn.snapshot.get(), p);
                }
                out.extend(v.version(t, txn.own(), txn.snapshot.get()).map(|r| (t.key.clone(), toast::without(&r, keep))));
            })?;
            toast::whole_rows(bt, tree, out.iter_mut().map(|(k, r)| (&*k, r)))?;
            Ok(out)
        })
    }

    pub fn get(&self, txn: &Txn, tree: TreeId, key: &[crate::types::Datum]) -> PgResult<Option<Row>> {
        self.get_some(txn, tree, key, None)
    }

    /// The same; large values of other columns than `keep` can be NULL
    pub fn get_some(&self, txn: &Txn, tree: TreeId, key: &[crate::types::Datum], keep: Option<&[bool]>) -> PgResult<Option<Row>> {
        self.read(txn, tree, |_| Read::Key(key), |bt, v, passed| {
            let l = bt.locate(tree, key)?;
            let Ok(i) = l.pos else { return Ok(None) };
            let t = bt.here().tuple(l.leaf, i);
            if let Some(p) = passed {
                v.passed(t, txn.own(), txn.snapshot.get(), p);
            }
            let mut r = v.version(t, txn.own(), txn.snapshot.get()).map(|r| toast::without(&r, keep));
            if let Some(r) = &mut r {
                toast::whole(bt, tree, key, r, None)?;
            }
            Ok(r)
        })
    }

    /// Latest versions regardless of snapshot, for uniqueness checks:
    /// (row, Some(oxid)) when another running transaction holds the row.
    pub fn scan_latest(&self, txn: &Txn, tree: TreeId) -> PgResult<Vec<(Row, Option<Oxid>)>> {
        Ok(self.latest(txn, tree, None)?.into_iter().map(|(_, r, h)| (r, h)).collect())
    }

    /// Like scan_latest, restricted to a key range; returns (key, holder).
    pub fn scan_latest_range(&self, txn: &Txn, tree: TreeId, range: &KeyRange) -> PgResult<Vec<(Key, Option<Oxid>)>> {
        Ok(self.latest(txn, tree, Some(range))?.into_iter().map(|(k, _, h)| (k, h)).collect())
    }

    fn latest(&self, txn: &Txn, tree: TreeId, range: Option<&KeyRange>) -> PgResult<Vec<(Key, Row, Option<Oxid>)>> {
        self.look(|bt, v, _| Self::latest_in(bt, v, txn, tree, range))
    }

    fn latest_in(bt: &mut dyn Walk, v: Versions, txn: &Txn, tree: TreeId, range: Option<&KeyRange>) -> PgResult<Vec<(Key, Row, Option<Oxid>)>> {
        let mut out: Vec<(Key, Row, Option<Oxid>)> = Vec::new();
        let mut add = |t: &LeafTuple| {
            if t.hdr.xact == txn.oxid() {
                if !t.hdr.deleted {
                    out.push((t.key.clone(), t.row.clone(), None));
                }
                return;
            }
            match v.xstate(t.hdr.xact) {
                // a running transaction's insert or delete: the value is in doubt
                XState::InProgress => out.push((t.key.clone(), t.row.clone(), Some(t.hdr.xact))),
                XState::Committed(c) if !t.hdr.deleted => {
                    if c > txn.snapshot.get() {
                        txn.met_newer.set(true);
                    }
                    out.push((t.key.clone(), t.row.clone(), None))
                }
                _ => {}
            }
        };
        match range {
            Some(r) => bt.for_each_range(tree, r, &mut add)?,
            None => bt.for_each(tree, &mut add)?,
        }
        toast::whole_rows(bt, tree, out.iter_mut().map(|(k, r, _)| (&*k, r)))?;
        Ok(out)
    }

    /// Lock `table` before changing its definition: running writers are
    /// waited for (the caller retries after [`Storage::wait`]), and those
    /// who come later wait.
    pub fn mark_ddl(&self, txn: &Txn, table: TreeId) -> PgResult<()> {
        self.ddl_lock(txn, table, LockMode::AccessExclusive)
    }

    /// The same for changes that others may read and lock rows during:
    /// CREATE TRIGGER, foreign keys
    pub fn mark_ddl_shared(&self, txn: &Txn, table: TreeId) -> PgResult<()> {
        self.ddl_lock(txn, table, LockMode::ShareRowExclusive)
    }

    /// The same for changes that leave the rows and what is done with them
    /// alone: others may write, too
    pub fn mark_ddl_beside_writers(&self, txn: &Txn, table: TreeId) -> PgResult<()> {
        self.ddl_lock(txn, table, LockMode::ShareUpdateExclusive)
    }

    /// CREATE INDEX: a ShareLock, but only one at a time
    pub fn mark_ddl_index(&self, txn: &Txn, table: TreeId) -> PgResult<()> {
        self.ddl_lock(txn, table, LockMode::Share)
    }

    /// LockDatabaseObject() of a schema that gets something new: it must not
    /// go meanwhile
    pub fn mark_ddl_use(&self, txn: &Txn, schema: TreeId) -> PgResult<()> {
        self.ddl_lock(txn, schema, LockMode::AccessShare)
    }

    fn ddl_lock(&self, txn: &Txn, table: TreeId, mode: LockMode) -> PgResult<()> {
        let mut g = self.lock();
        let own = txn.oxid();
        g.lock_table(txn, table, mode)?;
        if mode == LockMode::Share {
            g.take_lock(txn, LockTarget::NewIndex(table), LockMode::Exclusive, false)?;
        }
        // (what others write meanwhile is right under both definitions, so
        // neither side has to give up when it commits)
        if mode != LockMode::ShareUpdateExclusive && !txn.done.borrow().ddl.contains(&table) {
            txn.done.borrow_mut().ddl.push(table);
        }
        // Lock held, no writers running: a fresh snapshot sees every row the
        // table will have until we commit (if we haven't written anything yet).
        if txn.done.borrow().ops.is_empty() && txn.done.borrow().undo.is_empty() {
            let stale = g.last_write.get(&CATALOG_TREE).is_some_and(|c| *c > txn.snapshot.get());
            let snap = g.last_csn;
            txn.snapshot.set(snap);
            g.active.insert(own, snap);
            // The statement read the catalog under the old snapshot. Writing
            // that back would undo what was committed since, and no conflict
            // would show under the new snapshot: run it again from the start,
            // with the lock held. There is nobody to wait for.
            if stale {
                txn.wait_on.take();
                return Err(PgError::new(WAIT_SQLSTATE, "the catalog changed before the table was locked"));
            }
        }
        Ok(())
    }

    /// Rows as of the latest commit plus the transaction's own changes,
    /// whatever its snapshot: what the RI triggers check with
    /// (ri_PerformCheck's detectNewRows). A row that a running transaction
    /// has deleted comes with that transaction's id.
    pub fn scan_committed(&self, txn: &Txn, tree: TreeId) -> PgResult<Vec<(Key, Row, Option<Oxid>)>> {
        self.look(|bt, v, last| {
            if !bt.here().has_tree(tree) {
                return Err(PgError::new("XX000", format!("storage tree {tree} does not exist")));
            }
            let mut out: Vec<(Key, Row, Option<Oxid>)> = Vec::new();
            bt.for_each(tree, &mut |t| {
                if let Some(r) = v.read_version(t, txn.own(), last) {
                    let doubt = (t.hdr.deleted && t.hdr.xact != txn.oxid() && v.xstate(t.hdr.xact) == XState::InProgress).then_some(t.hdr.xact);
                    out.push((t.key.clone(), r, doubt));
                }
            })?;
            toast::whole_rows(bt, tree, out.iter_mut().map(|(k, r, _)| (&*k, r)))?;
            Ok(out)
        })
    }

    /// The rows of a tree as everybody but this transaction sees them
    pub fn scan_others(&self, tree: TreeId) -> PgResult<Vec<Row>> {
        self.look(|bt, v, last| {
            let mut out: Vec<(Key, Row)> = Vec::new();
            bt.for_each(tree, &mut |t| out.extend(v.read_version(t, (Oxid::MAX, UndoLoc::MAX), last).map(|r| (t.key.clone(), r))))?;
            toast::whole_rows(bt, tree, out.iter_mut().map(|(k, r)| (&*k, r)))?;
            Ok(out.into_iter().map(|(_, r)| r).collect())
        })
    }

    /// Ask the caller to wait for `holder`, as a conflicting write does.
    pub fn wait_error(&self, txn: &Txn, holder: Oxid) -> PgError {
        self.lock().wait_for(txn, holder);
        PgError::new(WAIT_SQLSTATE, "row is locked by another transaction")
    }

    /// The KEY SHARE lock of a foreign key on a visible row: until the
    /// transaction ends, nobody else can delete the row or change the
    /// columns `cols`. Other updates go on. Waits (WAIT_SQLSTATE) for a
    /// running transaction that has done either, and fails with 40001 when
    /// one has committed since the snapshot.
    pub fn lock_key_share(&self, txn: &Txn, tree: TreeId, key: &Key, cols: &[usize]) -> PgResult<()> {
        let mut g = self.lock();
        g.lock_table(txn, tree, LockMode::RowShare)?;
        let l = g.bt.locate(tree, key)?;
        let Ok(i) = l.pos else { return Err(serialization_failure()) };
        let mut t = g.bt.tuple(l.leaf, i).clone();
        g.whole(tree, key, &mut t.row, Some(cols))?;
        if t.hdr.xact != txn.oxid() {
            let seen = g.key_version(tree, &t, txn.own(), txn.snapshot.get(), cols)?;
            let changed = t.hdr.deleted || seen.is_none_or(|r| columns_differ(&r, &t.row, cols));
            // a running transaction has put the row back after a delete that
            // the snapshot does not see: if it aborts, there is no row
            let last = g.last_csn;
            let in_doubt = g.xstate(t.hdr.xact) == XState::InProgress;
            if in_doubt && !changed && g.key_version(tree, &t, txn.own(), last, cols)?.is_none_or(|r| columns_differ(&r, &t.row, cols)) {
                return Err(serialization_failure());
            }
            if changed {
                return Err(match g.xstate(t.hdr.xact) {
                    XState::InProgress => g.busy(txn, t.hdr.xact),
                    _ if t.hdr.deleted && !g.went_elsewhere(&t) => concurrent_delete(),
                    _ => serialization_failure(),
                });
            }
        }
        if let Some(h) = g.lock_holder(txn, &LockTag(tree, key.clone()), LockStrength::KeyShare) {
            return Err(g.busy(txn, h));
        }
        g.take_row_lock(txn, tree, key, LockStrength::KeyShare, cols);
        Ok(())
    }

    /// heap_lock_tuple(): lock a row that the snapshot shows, until the
    /// transaction ends. With KEY SHARE, `cols` are the columns of its
    /// unique keys.
    pub fn lock_row(&self, txn: &Txn, tree: TreeId, key: &Key, strength: LockStrength, cols: &[usize]) -> PgResult<RowLock> {
        crate::interrupt::check_for_interrupts()?;
        let mut g = self.lock();
        let own = txn.oxid();
        // if that has to wait, what is known of the table may be out of date
        // afterwards: the statement starts over
        g.lock_table(txn, tree, LockMode::RowShare)?;
        let l = g.bt.locate(tree, key)?;
        let Ok(i) = l.pos else { return Ok(RowLock::Gone) };
        let mut t = g.bt.tuple(l.leaf, i).clone();
        g.whole(tree, key, &mut t.row, Some(cols))?;
        let mut newer = false;
        if t.hdr.xact == own {
            if t.hdr.undo >= txn.hide.get() {
                return Ok(RowLock::Own);
            }
        } else {
            match g.xstate(t.hdr.xact) {
                XState::InProgress => {
                    // an update of other columns than the keys is FOR NO KEY
                    // UPDATE, and does not mind KEY SHARE
                    let last = g.last_csn;
                    let same = |r: Option<Row>| r.is_some_and(|r| !columns_differ(&r, &t.row, cols));
                    if strength != LockStrength::KeyShare || t.hdr.deleted || !same(g.key_version(tree, &t, txn.own(), last, cols)?) {
                        g.wait_for_row(txn, tree, key, t.hdr.xact, strength);
                        return Ok(RowLock::Busy);
                    }
                    if !same(g.key_version(tree, &t, txn.own(), txn.snapshot.get(), cols)?) {
                        return Err(serialization_failure());
                    }
                }
                XState::Committed(c) if c > txn.snapshot.get() => {
                    if t.hdr.deleted {
                        // it may go on under another key
                        return if g.went_elsewhere(&t) {
                            Err(serialization_failure())
                        } else if txn.read_committed.get() {
                            Ok(RowLock::Gone)
                        } else {
                            Err(concurrent_delete())
                        };
                    }
                    let keys_stay = strength == LockStrength::KeyShare && g.key_version(tree, &t, txn.own(), txn.snapshot.get(), cols)?.is_some_and(|r| !columns_differ(&r, &t.row, cols));
                    if !keys_stay {
                        if !txn.read_committed.get() {
                            return Err(serialization_failure());
                        }
                        newer = true;
                    }
                }
                _ if t.hdr.deleted => return Ok(RowLock::Gone),
                _ => {}
            }
        }
        if let Some(h) = g.lock_holder(txn, &LockTag(tree, key.clone()), strength) {
            g.wait_for_row(txn, tree, key, h, strength);
            return Ok(RowLock::Busy);
        }
        if let Some(h) = g.ahead(txn, tree, key) {
            g.wait_in_queue(txn, tree, key, h);
            return Ok(RowLock::Busy);
        }
        if txn.queued.borrow().is_some() {
            g.leave_queue(txn);
            self.cv.notify_all();
        }
        g.take_row_lock(txn, tree, key, strength, cols);
        if newer {
            g.whole(tree, key, &mut t.row, None)?;
            return Ok(RowLock::Changed(t.row));
        }
        Ok(RowLock::Done)
    }

    /// ExecUpdate() and ExecDelete() at a row that may have changed since the
    /// snapshot: lock it, and wait if that takes it. Its latest version, if
    /// there is one that is `still` to be changed
    pub fn latest_row(&self, txn: &Txn, tree: TreeId, key: &Key, strength: LockStrength, cols: &[usize], old: Row, still: impl FnOnce(&Row) -> PgResult<bool>) -> PgResult<Option<Row>> {
        loop {
            match self.lock_row(txn, tree, key, strength, cols)? {
                // (Own: the caller knows what to do about that)
                RowLock::Done | RowLock::Own => return Ok(Some(old)),
                RowLock::Gone => return Ok(None),
                RowLock::Busy => self.wait(txn)?,
                RowLock::Changed(r) => return Ok(still(&r)?.then_some(r)),
            }
        }
    }

    // ------------------------------------------------------------------
    // Writes
    // ------------------------------------------------------------------

    /// Insert, update or delete the row with `key`, taking the row lock.
    /// On a conflict with a running transaction this returns an error with
    /// WAIT_SQLSTATE and sets `txn.wait_on`; the caller rolls back to its
    /// statement mark, calls [`Storage::wait`] and retries.
    pub fn write(&self, txn: &Txn, tree: TreeId, key: Key, mode: WriteMode, row: Option<Row>) -> PgResult<Write> {
        crate::interrupt::check_for_interrupts()?;
        self.write_as(txn, tree, key, mode, row, Some(None))
    }

    /// The same for a new version of a table's row, whose large values are
    /// stored by the rules of the table
    pub fn write_row(&self, txn: &Txn, tree: TreeId, key: Key, mode: WriteMode, row: Row, rules: Option<toast::Rules>) -> PgResult<Write> {
        crate::interrupt::check_for_interrupts()?;
        self.write_as(txn, tree, key, mode, Some(row), Some(rules))
    }

    fn write_as(&self, txn: &Txn, tree: TreeId, key: Key, mode: WriteMode, mut row: Option<Row>, large: Large) -> PgResult<Write> {
        if txn.is_reader() {
            // PreventCommandIfParallelMode()
            return Err(PgError::new("25000", "cannot change data during a parallel operation"));
        }
        if tree == CATALOG_TREE
            && let Some(crate::types::Datum::Text(def)) = row.as_mut().and_then(|r| r.get_mut(2))
            && let Some(settled) = crate::literals::settle(def)?
        {
            *def = settled;
        }
        let mut g = self.lock();
        g.room()?;
        self.write_in(&mut g, txn, tree, key, mode, row, large)
    }

    /// Insert an entry of an index: its values stay as they are
    pub fn write_entry(&self, txn: &Txn, tree: TreeId, key: Key, included: Row) -> PgResult<Write> {
        crate::interrupt::check_for_interrupts()?;
        let mut g = self.lock();
        g.room()?;
        self.write_in(&mut g, txn, tree, key, WriteMode::Insert, Some(included), None)
    }

    /// Insert a row, or an entry of an index (which has no large values), unless there are others in `range`: then the first of
    /// them, and who holds it. Nobody can write in between
    pub fn insert_unless(&self, txn: &Txn, tree: TreeId, key: Key, row: Row, range: &KeyRange, large: Large) -> PgResult<Result<Write, (Key, Option<Oxid>)>> {
        crate::interrupt::check_for_interrupts()?;
        let mut g = self.lock();
        g.room()?;
        self.unless_in(&mut g, txn, tree, key, row, range, large)
    }

    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    fn unless_in(&self, g: &mut Inner, txn: &Txn, tree: TreeId, key: Key, row: Row, range: &KeyRange, large: Large) -> PgResult<Result<Write, (Key, Option<Oxid>)>> {
        let (bt, v) = g.split();
        if let Some((k, _, holder)) = Self::latest_in(bt, v, txn, tree, Some(range))?.into_iter().min_by_key(|x| x.2.is_some()) {
            if holder.is_none() {
                g.will_write(txn, tree, Some(&key), None)?;
            }
            return Ok(Err((k, holder)));
        }
        self.write_in(g, txn, tree, key, WriteMode::Insert, Some(row), large).map(Ok)
    }

    /// Several writes, one after the other, without the storage being locked
    /// for each of them. Returns what became of them, up to the first one
    /// that [`Op::stops`]. `live`: was the row written to which entries
    /// before the first row belong? Afterwards: the last one
    pub fn write_all(&self, txn: &Txn, live: &mut bool, ops: impl IntoIterator<Item = Op>) -> PgResult<Vec<Outcome>> {
        crate::interrupt::check_for_interrupts()?;
        if txn.is_reader() {
            return Err(PgError::new("25000", "cannot change data during a parallel operation"));
        }
        let mut out = Vec::new();
        let mut g = self.lock();
        g.room()?;
        let mut since = std::time::Instant::now();
        for op in ops {
            debug_assert_ne!(op.tree, CATALOG_TREE);
            if op.entry && !*live {
                out.push(Outcome::Skipped);
                continue;
            }
            // (others get their turn: a large value takes its time)
            if since.elapsed() > STEP {
                drop(g);
                std::thread::yield_now();
                g = self.lock();
                g.room()?;
                since = std::time::Instant::now();
            }
            let (entry, stops) = (op.entry, op.stops);
            let o = match op.unless {
                Some(range) => match self.unless_in(&mut g, txn, op.tree, op.key, op.row.unwrap_or_default(), &range, op.large)? {
                    Ok(w) => Outcome::Is(w),
                    Err((k, holder)) => Outcome::Other(k, holder),
                },
                None => Outcome::Is(self.write_in(&mut g, txn, op.tree, op.key, op.mode, op.row, op.large)?),
            };
            let done = o == Outcome::Is(Write::Done);
            out.push(o);
            if !entry {
                *live = done;
            }
            if !done && stops {
                break;
            }
        }
        Ok(out)
    }

    fn write_in(&self, g: &mut Inner, txn: &Txn, tree: TreeId, key: Key, mode: WriteMode, row: Option<Row>, large: Large) -> PgResult<Write> {
        if g.dir.is_none() {
            return self.write_now(g, txn, tree, key, mode, row, large);
        }
        let given = crate::memory::of_row(&key) + row.as_ref().map_or(0, |r| crate::memory::of_row(r));
        crate::memory::not_mine(given, || self.write_now(g, txn, tree, key, mode, row, large))
    }

    #[allow(clippy::too_many_arguments)]
    fn write_now(&self, g: &mut Inner, txn: &Txn, tree: TreeId, key: Key, mode: WriteMode, mut row: Option<Row>, large: Large) -> PgResult<Write> {
        let mut logged = false;
        let moved = mode == WriteMode::Move;
        let mode = if moved { WriteMode::Delete } else { mode };
        let own = txn.oxid();
        if tree & toast::TOAST == 0 {
            if tree != CATALOG_TREE {
                g.lock_table(txn, tree, LockMode::RowExclusive)?;
            }
            txn.done.borrow_mut().wrote.insert(tree);
        }
        let horizon = g.horizon();
        let l = g.bt.locate(tree, &key)?;
        let loc = match l.pos {
            Ok(i) => {
                let t = g.bt.tuple(l.leaf, i).clone();
                if t.hdr.xact != own {
                    match g.xstate(t.hdr.xact) {
                        XState::InProgress => {
                            if mode == WriteMode::Insert {
                                g.wait_for(txn, t.hdr.xact);
                            } else {
                                g.wait_for_row(txn, tree, &key, t.hdr.xact, if mode == WriteMode::Delete { LockStrength::Update } else { LockStrength::NoKeyUpdate });
                            }
                            return Err(PgError::new(WAIT_SQLSTATE, "row is locked by another transaction"));
                        }
                        XState::Committed(c) if c > txn.snapshot.get() && mode != WriteMode::Insert && !txn.latest.get() => {
                            return Err(if t.hdr.deleted && !g.went_elsewhere(&t) { concurrent_delete() } else { serialization_failure() });
                        }
                        XState::Committed(c) if c > txn.snapshot.get() && !t.hdr.deleted && mode == WriteMode::Insert => txn.met_newer.set(true),
                        _ => {}
                    }
                }
                let exists = !t.hdr.deleted;
                // (before a duplicate key is found: _bt_check_unique())
                g.will_write(txn, tree, Some(&key), (mode != WriteMode::Insert).then_some(t.hdr.xact))?;
                match mode {
                    WriteMode::Insert if exists => return Ok(Write::Duplicate),
                    WriteMode::Update | WriteMode::Delete if !exists => return Ok(Write::NotFound),
                    _ => {}
                }
                // row locks of other transactions; KEY SHARE only stops
                // deletes and changes of the columns it protects
                if !g.row_locks.is_empty() && mode != WriteMode::Insert {
                    let mut now = t.row.clone();
                    g.whole(tree, &key, &mut now, None)?;
                    let holder = g.row_locks.get(&LockTag(tree, key.clone())).and_then(|l| {
                        l.iter()
                            .find(|h| {
                                h.by != own
                                    && (h.strength != LockStrength::KeyShare || mode == WriteMode::Delete || row.as_ref().is_some_and(|r| columns_differ(&now, r, &h.cols)))
                            })
                            .map(|h| h.by)
                    });
                    if let Some(h) = holder {
                        let e = g.busy(txn, h);
                        g.wait_for_row(txn, tree, &key, h, LockStrength::Update);
                        return Err(e);
                    }
                }
                if mode != WriteMode::Insert && !g.queues.is_empty() {
                    if let Some(h) = g.ahead(txn, tree, &key) {
                        let e = g.busy(txn, h);
                        g.wait_in_queue(txn, tree, &key, h);
                        return Err(e);
                    }
                    if txn.queued.borrow().is_some() {
                        g.leave_queue(txn);
                        self.cv.notify_all();
                    }
                }
                if let Some(rules) = &large {
                    match (&mut row, mode) {
                        (Some(r), WriteMode::Insert) => self.toast(g, txn, tree, &key, r, None, rules)?,
                        (Some(r), WriteMode::Update) => self.toast(g, txn, tree, &key, r, Some(&t.row), rules)?,
                        _ => {
                            for (c, d) in t.row.iter().enumerate() {
                                self.delete_chunks(g, txn, tree, &key, c, d)?;
                            }
                        }
                    }
                }
                let reserve = t.reserve.max(t.data_size() as u32);
                let new_row = match mode {
                    WriteMode::Delete => t.row.clone(),
                    _ => row.clone().expect("row for insert/update"),
                };
                let probe = LeafTuple { key: key.clone(), hdr: TupleHdr::frozen(), row: new_row.clone(), reserve };
                Btrees::check_tuple_size(&probe)?;
                let loc = g.undo.push(UndoRec { writer: own, tree, key: key.clone(), prev: Some((t.hdr.clone(), t.row.clone(), t.reserve)), deleted: mode == WriteMode::Delete, moved });
                let hdr = TupleHdr { xact: own, deleted: mode == WriteMode::Delete, undo: loc };
                g.bt.replace(l.leaf, i, LeafTuple { key: key.clone(), hdr, row: new_row, reserve });
                let Inner { bt, xacts, .. } = &mut *g;
                if bt.overfull(l.leaf) {
                    bt.refit(tree, &key, &|x| {
                        x.hdr.deleted
                            && (x.hdr.xact == 0 || matches!(xacts.get(&x.hdr.xact), Some(XState::Committed(c)) if *c <= horizon) || !xacts.contains_key(&x.hdr.xact))
                    })?;
                }
                loc
            }
            Err(_) => {
                if mode != WriteMode::Insert {
                    return Ok(Write::NotFound);
                }
                g.will_write(txn, tree, Some(&key), None)?;
                let mut row = row.take().expect("row for insert");
                if let Some(rules) = &large {
                    self.toast(g, txn, tree, &key, &mut row, None, rules)?;
                }
                txn.done.borrow_mut().ops.put(tree, &key, &row);
                logged = true;
                let undone = |e| {
                    let n = txn.done.borrow().ops.len();
                    txn.done.borrow_mut().ops.truncate(n - 1)?;
                    Err(e)
                };
                let t = LeafTuple::new(key.clone(), TupleHdr { xact: own, deleted: false, undo: 0 }, row);
                if let Err(e) = Btrees::check_tuple_size(&t) {
                    return undone(e);
                }
                let loc = g.undo.push(UndoRec { writer: own, tree, key: key.clone(), prev: None, deleted: false, moved: false });
                let mut t = t;
                t.hdr.undo = loc;
                let Inner { bt, xacts, .. } = &mut *g;
                let dead = |x: &LeafTuple| {
                    x.hdr.deleted
                        && (x.hdr.xact == 0 || matches!(xacts.get(&x.hdr.xact), Some(XState::Committed(c)) if *c <= horizon) || !xacts.contains_key(&x.hdr.xact))
                };
                if let Err(e) = bt.insert_at(tree, l, t, &dead) {
                    g.undo.pop_back();
                    return undone(e);
                }
                loc
            }
        };
        txn.done.borrow_mut().undo.push(loc);
        match &row {
            _ if logged => {}
            Some(row) if mode != WriteMode::Delete => txn.done.borrow_mut().ops.put(tree, &key, row),
            _ => txn.done.borrow_mut().ops.push(WalOp::Delete { tree, key }),
        }
        if g.dir.is_some() {
            txn.done.borrow_mut().ops.spill()?;
        }
        Ok(Write::Done)
    }

    // ------------------------------------------------------------------
    // DDL and non-transactional counters
    // ------------------------------------------------------------------

    pub fn create_tree(&self, txn: &Txn, tree: TreeId) -> PgResult<()> {
        let mut g = self.lock();
        g.bt.create_tree(tree)?;
        txn.done.borrow_mut().created.push(tree);
        txn.done.borrow_mut().ops.push(WalOp::CreateTree { tree });
        Ok(())
    }

    /// Drop takes effect at commit; storage is reclaimed once no snapshot
    /// can see the table any more.
    pub fn drop_tree(&self, txn: &Txn, tree: TreeId) {
        txn.done.borrow_mut().dropped.push(tree);
        txn.done.borrow_mut().ops.push(WalOp::DropTree { tree });
    }

    pub fn alloc_oid(&self) -> u32 {
        let mut g = self.lock();
        let o = g.next_oid;
        g.next_oid += 1;
        let next = g.next_oid;
        if let Some(w) = g.wal.as_mut() {
            w.append(&WalRecord::Oid { next });
            let _ = w.flush(false);
        }
        o
    }

    /// nextval() of a table-local sequence (serial column or hidden ctid).
    pub fn nextval(&self, tree: TreeId, col: u16) -> i64 {
        let mut g = self.lock();
        let v = {
            let e = g.seqs.entry((tree, col)).or_insert(0);
            *e += 1;
            *e
        };
        if let Some(w) = g.wal.as_mut() {
            w.append(&WalRecord::Seq { tree, col, value: v });
            // written out (not fsynced) right away; commits that use the value make it durable
            let _ = w.flush(false);
        }
        v
    }

    /// Last value handed out by a table-local sequence (0 if none yet).
    pub fn seq_value(&self, tree: TreeId, col: u16) -> i64 {
        self.lock().seqs.get(&(tree, col)).copied().unwrap_or(0)
    }

    /// Move a sequence forward to at least `value` (ALTER TABLE moving a
    /// serial column). Like nextval, not transactional: at worst it leaves
    /// a gap.
    pub fn seq_advance(&self, tree: TreeId, col: u16, value: i64) {
        let mut g = self.lock();
        let e = g.seqs.entry((tree, col)).or_insert(0);
        if *e >= value {
            return;
        }
        *e = value;
        if let Some(w) = g.wal.as_mut() {
            w.append(&WalRecord::Seq { tree, col, value });
            let _ = w.flush(false);
        }
    }

    /// The state of a sequence object, if it has one yet.
    pub fn seq_get(&self, tree: TreeId, col: u16) -> Option<SeqVal> {
        self.lock().seq_state.get(&(tree, col)).copied()
    }

    /// Read-modify-write of a sequence's state under the storage lock
    /// (the buffer lock of nextval_internal()); the new state is logged
    /// right away, not transactionally.
    pub fn seq_update<R>(&self, tree: TreeId, col: u16, f: impl FnOnce(Option<SeqVal>) -> PgResult<(SeqVal, R)>) -> PgResult<R> {
        let mut g = self.lock();
        let cur = g.seq_state.get(&(tree, col)).copied();
        let (v, r) = f(cur)?;
        g.seq_state.insert((tree, col), v);
        if let Some(w) = g.wal.as_mut() {
            w.append(&WalRecord::SeqSet { tree, col, last: v.last, log_cnt: v.log_cnt, called: v.called });
            let _ = w.flush(false);
        }
        Ok(r)
    }

    /// Write what has changed since the last checkpoint. Others wait for a
    /// moment only: most pages are written before that, step by step, and
    /// brought to the disk after it. Whatever is committed meanwhile goes to
    /// another file of the log, and until the new image is there, recovery
    /// begins with the old one and reads both
    pub fn checkpoint(&self) -> PgResult<()> {
        self.checkpoint_of(&[])
    }

    /// The same; of the trees in `compact`, blocks at the end of the files
    /// move to free ones before them
    fn checkpoint_of(&self, compact: &[TreeId]) -> PgResult<()> {
        let _one = self.checkpointing.lock().unwrap_or_else(|p| {
            self.checkpointing.clear_poison();
            p.into_inner()
        });
        self.checkpoint_alone(compact)
    }

    /// (who calls it has `checkpointing`)
    fn checkpoint_alone(&self, compact: &[TreeId]) -> PgResult<()> {
        let Some(dir) = self.share().dir.clone() else { return Ok(()) };
        CHECKPOINTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.purge_all();
        let above = self.share().bt.trees.values().filter_map(|t| Some((t.id, first_to_move(&t.file, compact.contains(&t.id))?))).collect();
        let new = self.share().wal_no + 1;
        self.write_ahead(new as u32, &above)?;

        // the next file of the log
        let mut wal = WalWriter::open(&wal_path(&dir, new), 0, 0)?;
        wal.sync = self.share().opts.sync_commit;
        wal.flush(true)?;
        if let Ok(d) = fs::File::open(dir.join("wal")) {
            let _ = d.sync_all();
        }
        // (so that little of the old one is left to sync below)
        let old = self.lock().end_of_log();
        if let Ok(Some((file, end))) = old {
            let synced = self.share().synced.clone();
            let _ = synced.wait(&file, end);
        }

        let mut g = self.lock();
        // What is in the old file has to be on disk before there is anything
        // in the new one. If it does not get there, the image has to replace
        // it, and nobody can do anything before that
        let alone = g.end_of_log().and_then(|l| l.map(|(file, end)| g.synced.clone().wait(&file, end)).transpose());
        let alone = match alone {
            Ok(end) => {
                g.finish_commits(end.unwrap_or(0));
                false
            }
            // (their sessions take them back)
            Err(_) => {
                let list = std::mem::take(&mut g.committing);
                g.lost.extend(list.into_iter().map(|c| c.oxid));
                true
            }
        };
        let mut plan = g.plan(&dir, new, &above)?;
        let r = if alone {
            let r = plan.write();
            if r.is_ok() {
                g.next_log(new, wal);
            }
            r
        } else {
            g.next_log(new, wal);
            drop(g);
            self.cv.notify_all();
            let r = plan.write();
            g = self.lock();
            r
        };
        g.end_plan(plan, r.is_ok());
        r?;
        let _ = g.room();
        Ok(())
    }

    /// Write changed leaves, a few at a time, so that few are left for the
    /// moment when nobody else can do anything. They are as in a checkpoint
    /// that failed: their blocks are known, but no image on disk has them
    fn write_ahead(&self, ckpt: u32, above: &HashMap<TreeId, BlockNo>) -> PgResult<()> {
        // trees with pages that are on their way to the disk, and how many
        let (mut touched, mut unsynced) = (BTreeSet::new(), 0);
        // (what changes meanwhile is for the next round)
        for _ in 0..3 {
            let mut ids: Vec<TreeId> = self.share().bt.trees.keys().copied().collect();
            ids.sort_unstable();
            let (mut i, mut from, mut written) = (0, None, 0);
            while i < ids.len() {
                let start = std::time::Instant::now();
                let n = written;
                {
                    let mut g = self.lock();
                    let _ = g.room();
                    while i < ids.len() && start.elapsed() < STEP {
                        let before = written;
                        from = write_leaves(&mut g, ids[i], from, ckpt, above.get(&ids[i]).copied(), start + STEP, &mut written)?;
                        if written > before {
                            touched.insert(ids[i]);
                        }
                        i += from.is_none() as usize;
                    }
                }
                if written > n {
                    // (who waits for the lock gets it)
                    std::thread::sleep(PAUSE);
                }
                // all of it at once would hold up the log on the same disk
                // (checkpoint_flush_after)
                unsynced += written - n;
                if unsynced >= FLUSH_AFTER {
                    let files: Vec<_> = {
                        let g = self.share();
                        touched.iter().filter_map(|t| g.bt.trees.get(t)?.file.file.clone()).collect()
                    };
                    files.iter().try_for_each(|f| f.sync_data()).map_err(io_err)?;
                    touched.clear();
                    unsynced = 0;
                }
            }
            if written < 256 {
                break;
            }
        }
        Ok(())
    }
}

/// How long write_ahead() has the storage at a time, and leaves it then
const STEP: std::time::Duration = std::time::Duration::from_millis(1);
const PAUSE: std::time::Duration = std::time::Duration::from_micros(300);
/// So many pages go to the disk together
const FLUSH_AFTER: usize = 256;

// ----------------------------------------------------------------------
// Copy-on-write checkpoint
// ----------------------------------------------------------------------

/// The data of a sequence relation (FormData_pg_sequence_data)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SeqVal {
    pub last: i64,
    pub log_cnt: i64,
    pub called: bool,
}

const CONTROL_MAGIC: u32 = 0x5245_4354; // "RECT"
const MAP_MAGIC: u32 = 0x5245_4D50; // "REMP"

fn map_path(dir: &Path, tree: TreeId, chkp: u64) -> PathBuf {
    dir.join("trees").join(format!("{tree}.{chkp}.map"))
}

fn wal_path(dir: &Path, chkp: u64) -> PathBuf {
    dir.join("wal").join(format!("{chkp}.wal"))
}

pub(crate) fn write_durable(path: &Path, data: &[u8]) -> PgResult<()> {
    use std::io::Write as _;
    let tmp = path.with_extension("tmp");
    {
        let mut f = fs::File::create(&tmp).map_err(io_err)?;
        f.write_all(data).map_err(io_err)?;
        f.sync_all().map_err(io_err)?;
    }
    fs::rename(&tmp, path).map_err(io_err)?;
    if let Some(parent) = path.parent() {
        if let Ok(d) = fs::File::open(parent) {
            let _ = d.sync_all();
        }
    }
    Ok(())
}

pub(crate) fn with_crc(mut b: Vec<u8>) -> Vec<u8> {
    let c = codec::crc32c(&b);
    codec::put_u32(&mut b, c);
    b
}

pub(crate) fn check_crc(b: &[u8]) -> Option<&[u8]> {
    if b.len() < 4 {
        return None;
    }
    let (body, c) = b.split_at(b.len() - 4);
    (codec::crc32c(body) == u32::from_le_bytes(c.try_into().ok()?)).then_some(body)
}

/// Write the image of a page (and, for inner pages, its in-memory
/// subtree). Unchanged pages keep their block; changed ones go to free
/// blocks. Returns the page's block in the new image.
/// Blocks from `above` on move to free ones before it.
fn write_page(g: &mut Inner, tree: TreeId, pid: PageId, ckpt: u32, horizon: Csn, above: Option<BlockNo>) -> PgResult<BlockNo> {
    let moves = |b: BlockNo| above.is_some_and(|a| b >= a);
    let is_leaf = matches!(g.bt.body(pid), Body::Leaf(_));
    if is_leaf {
        let p = g.bt.page(pid);
        if let Some(b) = p.block
            && !p.dirty
            && !moves(b)
            && p.pending.iter().all(|x| g.xstate(*x) == XState::InProgress)
        {
            return Ok(b);
        }
        // freeze tuples visible to everyone and drop dead ones (page-level cleanup)
        let mut pending = vec![];
        let states: Vec<XState> = match g.bt.body(pid) {
            Body::Leaf(items) => items.iter().map(|t| g.xstate(t.hdr.xact)).collect(),
            _ => unreachable!(),
        };
        if let Body::Leaf(items) = g.bt.body_mut(pid) {
            let mut keep = Vec::with_capacity(items.len());
            for (mut t, s) in std::mem::take(items).into_iter().zip(states) {
                match s {
                    XState::Committed(c) if c <= horizon => {
                        if t.hdr.deleted {
                            continue;
                        }
                        t.hdr = TupleHdr::frozen();
                        t.reserve = 0;
                    }
                    XState::InProgress if !pending.contains(&t.hdr.xact) => pending.push(t.hdr.xact),
                    _ => {}
                }
                keep.push(t);
            }
            *items = keep;
        }
        {
            let block = g.bt.page(pid).block;
            // the image holds the latest committed version of every row
            let rows: Vec<(Key, Row)> = match g.bt.body(pid) {
                Body::Leaf(items) => items.iter().filter_map(|t| g.read_version(t, (0, 0), g.last_csn).map(|r| (t.key.clone(), r))).collect(),
                _ => unreachable!(),
            };
            undo::check()?;
            let refs: Vec<(&Key, &Row)> = rows.iter().map(|(k, r)| (k, r)).collect();
            let img = btree::serialize_leaf(&refs, ckpt);
            let b = g.bt.write_new(tree, &img)?;
            if let Some(old) = block {
                g.bt.trees.get_mut(&tree).unwrap().file.release(old);
            }
            let p = g.bt.page_mut(pid);
            p.block = Some(b);
            p.dirty = false;
            p.pending = pending;
            return Ok(b);
        }
    }

    let n = match g.bt.body(pid) {
        Body::Inner { children, .. } => children.len(),
        _ => unreachable!(),
    };
    let blocks = (0..n).map(|i| write_child(g, tree, pid, i, ckpt, horizon, above)).collect::<PgResult<Vec<BlockNo>>>()?;
    let (dirty, block) = {
        let p = g.bt.page(pid);
        (p.dirty, p.block)
    };
    if dirty || block.is_none_or(moves) {
        let img = match g.bt.body(pid) {
            Body::Inner { level, keys, .. } => btree::serialize_inner(*level, keys, &blocks, ckpt),
            _ => unreachable!(),
        };
        let b = g.bt.write_new(tree, &img)?;
        if let Some(old) = block {
            g.bt.trees.get_mut(&tree).unwrap().file.release(old);
        }
        let p = g.bt.page_mut(pid);
        p.block = Some(b);
        p.dirty = false;
        return Ok(b);
    }
    Ok(block.unwrap())
}

/// The same for child `i` of an inner page. If it gets another block, the
/// inner page has changed, too: it is written later, or by the next
/// checkpoint if this one fails
fn write_child(g: &mut Inner, tree: TreeId, pid: PageId, i: usize, ckpt: u32, horizon: Csn, above: Option<BlockNo>) -> PgResult<BlockNo> {
    let moves = |b: BlockNo| above.is_some_and(|a| b >= a);
    let (level, mut dl) = match g.bt.body(pid) {
        Body::Inner { level, children, .. } => (*level, children[i]),
        _ => unreachable!(),
    };
    let mut visited = false;
    if let Downlink::Swap(s) = dl {
        // (its image may still be right; if not, it comes back, and goes
        // again)
        match g.bt.swapped_block(s, &|x| g.xstate(x) == XState::InProgress).filter(|b| !moves(*b)) {
            Some(b) => return Ok(b),
            None => visited = true,
        }
    }
    // (what is below an inner page may have to move)
    if visited || (above.is_some() && level > 1 && matches!(dl, Downlink::Disk(_))) {
        dl = Downlink::Mem(g.bt.child(tree, pid, i)?);
    }
    match dl {
        Downlink::Disk(b) if moves(b) => {
            let b = g.bt.move_block(tree, b)?;
            let p = g.bt.page_mut(pid);
            p.dirty = true;
            if let Body::Inner { children, .. } = &mut p.body {
                children[i] = Downlink::Disk(b);
            }
            Ok(b)
        }
        Downlink::Disk(b) => Ok(b),
        Downlink::Swap(_) => unreachable!("seen above"),
        Downlink::Mem(c) => {
            let before = g.bt.page(c).block;
            let b = write_page(g, tree, c, ckpt, horizon, above)?;
            if before != Some(b) {
                g.bt.page_mut(pid).dirty = true;
            }
            if visited && evictable(g, c) {
                g.bt.evict_child(pid, i, b);
            } else if visited {
                // (if that fails, it stays)
                let _ = g.bt.swap_out(pid, i);
            }
            Ok(b)
        }
    }
}

/// Write changed leaves of a tree from a key on, until some time; `written`
/// counts them. Returns where to go on
fn write_leaves(g: &mut Inner, tree: TreeId, mut from: Option<Key>, ckpt: u32, above: Option<BlockNo>, until: std::time::Instant, written: &mut usize) -> PgResult<Option<Key>> {
    let horizon = g.horizon();
    loop {
        // (it may be gone meanwhile)
        let Some(root) = g.bt.trees.get(&tree).map(|t| t.root) else { return Ok(None) };
        let mut pid = match root {
            Downlink::Disk(_) if above.is_none() => return Ok(None),
            _ => g.bt.root_page(tree)?,
        };
        let mut path = vec![];
        // the lowest inner page on the way to the key, if it is in memory
        let (first, n) = loop {
            let (level, idx, dl, n) = match g.bt.body(pid) {
                // (a tree of one page is for the end)
                Body::Leaf(_) => return Ok(None),
                Body::Inner { level, keys, children } => {
                    let idx = from.as_ref().map_or(0, |f| keys.partition_point(|k| codec::cmp_keys(k, f).is_le()));
                    (*level, idx, children[idx], children.len())
                }
            };
            if level == 1 {
                break (idx, n);
            }
            path.push((pid, idx));
            match dl {
                Downlink::Mem(c) => pid = c,
                Downlink::Disk(_) if above.is_none() => break (0, 0),
                _ => pid = g.bt.child(tree, pid, idx)?,
            }
        };
        for i in first..n {
            let count = |g: &Inner| g.bt.trees[&tree].file.allocated.len() + g.bt.trees[&tree].file.free.len();
            let before = (g.bt.page(pid).dirty, count(g));
            let old = if let Body::Inner { children, .. } = g.bt.body(pid) { children[i] } else { unreachable!() };
            let was = if let Downlink::Mem(c) = old { g.bt.page(c).block } else { None };
            let b = write_child(g, tree, pid, i, ckpt, horizon, above)?;
            *written += (if matches!(old, Downlink::Mem(_)) { was != Some(b) } else { before != (g.bt.page(pid).dirty, count(g)) }) as usize;
            if i + 1 < n && std::time::Instant::now() >= until {
                let Body::Inner { keys, .. } = g.bt.body(pid) else { unreachable!() };
                return Ok(Some(keys[i].clone()));
            }
        }
        from = g.bt.bounds(&path).1;
        if from.is_none() || std::time::Instant::now() >= until {
            return Ok(from);
        }
    }
}

fn evictable(g: &Inner, pid: PageId) -> bool {
    let p = g.bt.page(pid);
    if p.dirty || p.block.is_none() || !p.pending.is_empty() {
        return false;
    }
    match &p.body {
        Body::Leaf(items) => items.iter().all(|t| t.hdr.xact == 0),
        Body::Inner { children, .. } => children.iter().all(|c| matches!(c, Downlink::Disk(_))),
    }
}

static CHECKPOINTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// So many blocks move in one checkpoint at most
const MOVES: usize = 4096;

/// Where the part of a file begins whose blocks the next checkpoint should
/// move to free ones before it. That is done once more than half of a file is
/// free; `all`: for VACUUM FULL, in any case
fn first_to_move(f: &btree::TreeFile, all: bool) -> Option<BlockNo> {
    let used = f.used.len() as u32;
    if !all && (f.nblocks < 64 || f.nblocks / 2 <= used) {
        return None;
    }
    // (some room for pages that are written anyway)
    let keep = used + if all { used / 64 + 4 } else { used / 8 + 16 };
    let most = f.used.iter().rev().nth(MOVES - 1).copied().unwrap_or(0);
    (keep < f.nblocks).then_some(keep.max(most))
}

/// An image that is not on disk yet: what has to be written for it when its
/// pages are in the files of the trees
struct Plan {
    dir: PathBuf,
    /// its number
    new: u64,
    control: Vec<u8>,
    trees: Vec<TreePlan>,
    /// the maps of the trees of this image, and of the one before
    maps: BTreeMap<TreeId, u64>,
    old_maps: BTreeMap<TreeId, u64>,
    /// the first file of the log that the one before needs
    old: u64,
    /// files of trees that no image has any more
    dropped: Vec<PathBuf>,
}

/// A tree that has changed: what its TreeFile had, and will have. Nobody else
/// needs any of this before the next checkpoint
struct TreePlan {
    id: TreeId,
    root: BlockNo,
    file: Option<Arc<fs::File>>,
    nblocks: u32,
    used: BTreeSet<BlockNo>,
    free: Vec<BlockNo>,
    allocated: BTreeSet<BlockNo>,
    released: Vec<BlockNo>,
}

impl Plan {
    /// Without the storage: bring all to the disk, and make the image the
    /// current one
    fn write(&mut self) -> PgResult<()> {
        let mut after = Vec::with_capacity(self.trees.len());
        for t in &self.trees {
            if let Some(f) = &t.file {
                f.sync_data().map_err(io_err)?;
            }
            let mut used = t.used.clone();
            used.extend(t.allocated.iter().copied());
            for b in &t.released {
                used.remove(b);
            }
            let nblocks = used.last().map_or(0, |b| b + 1);
            let mut m = Vec::new();
            codec::put_u32(&mut m, MAP_MAGIC);
            codec::put_u32(&mut m, t.root);
            codec::put_u32(&mut m, nblocks);
            codec::put_u32(&mut m, used.len() as u32);
            for b in &used {
                codec::put_u32(&mut m, *b);
            }
            #[cfg(test)]
            may_write()?;
            write_durable(&map_path(&self.dir, t.id, self.new), &with_crc(m))?;
            after.push((nblocks, used));
        }
        #[cfg(test)]
        may_write()?;
        // the control file switch makes the checkpoint current
        write_durable(&self.dir.join("control"), &self.control)?;

        // the old image's blocks are free from now on
        for (t, (nblocks, used)) in self.trees.iter_mut().zip(after) {
            if nblocks < t.nblocks
                && let Some(f) = &t.file
            {
                // (if that fails, it is done at the next start)
                let _ = f.set_len(nblocks as u64 * btree::BLCKSZ as u64);
            }
            t.free = (0..nblocks).filter(|b| !used.contains(b)).rev().collect();
            (t.nblocks, t.used) = (nblocks, used);
        }
        for (id, no) in self.old_maps.iter().filter(|(id, no)| self.maps.get(id) != Some(no)) {
            let _ = fs::remove_file(map_path(&self.dir, *id, *no));
        }
        for no in self.old..self.new {
            let _ = fs::remove_file(wal_path(&self.dir, no));
        }
        for p in self.dropped.drain(..) {
            space::remove(&p);
        }
        Ok(())
    }
}

impl Inner {
    /// Write out what the log has so far; its file, and where it ends
    fn end_of_log(&mut self) -> PgResult<Option<(Arc<fs::File>, u64)>> {
        let Inner { wal: Some(w), synced, .. } = self else { return Ok(None) };
        w.flush(false)?;
        w.written(synced);
        Ok(Some((w.file(), w.end())))
    }

    /// The log goes on in another file
    fn next_log(&mut self, no: u64, mut w: WalWriter) {
        let start = self.wal.as_ref().map_or(0, WalWriter::end);
        w.begin_at(start);
        self.wal = Some(w);
        self.wal_no = no;
        self.synced.begin(start);
    }

    /// The image of this moment: write the pages that write_ahead() has not
    /// written, and note the rest
    fn plan(&mut self, dir: &Path, new: u64, above: &HashMap<TreeId, BlockNo>) -> PgResult<Plan> {
        let horizon = self.horizon();
        // reclaim dropped trees nobody can see any more
        let mut dropped = std::mem::take(&mut self.dead_files);
        for (t, c) in std::mem::take(&mut self.pending_drops) {
            if c <= horizon {
                dropped.extend(self.drop_trees(t).into_iter().map(|(_, p)| p));
            } else {
                self.pending_drops.push((t, c));
            }
        }
        let mut ids: Vec<TreeId> = self.bt.trees.keys().copied().collect();
        ids.sort_unstable();
        let mut roots = Vec::with_capacity(ids.len());
        for &id in &ids {
            let above = above.get(&id).copied();
            let root = match self.bt.trees[&id].root {
                Downlink::Disk(b) if above.is_none() => Ok(b),
                _ => self.bt.root_page(id).and_then(|pid| write_page(self, id, pid, new as u32, horizon, above)),
            };
            match root {
                Ok(b) => roots.push(b),
                Err(e) => {
                    self.dead_files = dropped;
                    return Err(e);
                }
            }
        }
        // (nothing fails from here on)
        let (mut maps, mut trees) = (BTreeMap::new(), Vec::new());
        for (&id, &root) in ids.iter().zip(&roots) {
            let f = &mut self.bt.trees.get_mut(&id).expect("tree").file;
            let same = f.root == Some(root) && f.allocated.is_empty() && f.released.is_empty();
            if let Some(no) = self.maps.get(&id).filter(|_| same) {
                maps.insert(id, *no);
                continue;
            }
            maps.insert(id, new);
            trees.push(TreePlan {
                id,
                root,
                file: f.file.clone(),
                nblocks: f.nblocks,
                used: std::mem::take(&mut f.used),
                free: std::mem::take(&mut f.free),
                allocated: std::mem::take(&mut f.allocated),
                released: std::mem::take(&mut f.released),
            });
        }

        let mut c = Vec::new();
        codec::put_u32(&mut c, CONTROL_MAGIC);
        codec::put_u64(&mut c, new);
        codec::put_u64(&mut c, self.last_csn);
        codec::put_u64(&mut c, self.next_oxid);
        codec::put_u32(&mut c, self.next_oid);
        codec::put_u32(&mut c, self.seqs.len() as u32);
        for ((t, col), v) in &self.seqs {
            codec::put_u32(&mut c, *t);
            codec::put_u16(&mut c, *col);
            codec::put_u64(&mut c, *v as u64);
        }
        codec::put_u32(&mut c, ids.len() as u32);
        for id in &ids {
            codec::put_u32(&mut c, *id);
        }
        // sequence objects (absent in control files of older versions)
        codec::put_u32(&mut c, self.seq_state.len() as u32);
        for ((t, col), v) in &self.seq_state {
            codec::put_u32(&mut c, *t);
            codec::put_u16(&mut c, *col);
            codec::put_u64(&mut c, v.last as u64);
            codec::put_u64(&mut c, v.log_cnt as u64);
            c.push(v.called as u8);
        }
        // which checkpoint wrote the map of each tree (absent in older ones,
        // too: then it is this one)
        codec::put_u32(&mut c, ids.len() as u32);
        for id in &ids {
            codec::put_u64(&mut c, maps[id]);
        }
        Ok(Plan { dir: dir.to_path_buf(), new, control: with_crc(c), trees, maps, old_maps: self.maps.clone(), old: self.chkp, dropped })
    }

    /// The image is there, or it could not be written: then the next
    /// checkpoint does it, and the log is needed from the old image on
    fn end_plan(&mut self, plan: Plan, done: bool) {
        for t in plan.trees {
            let Some(f) = self.bt.trees.get_mut(&t.id).map(|x| &mut x.file) else { continue };
            (f.used, f.free, f.nblocks) = (t.used, t.free, t.nblocks);
            if done {
                f.root = Some(t.root);
            } else {
                f.allocated = t.allocated;
                for b in std::mem::replace(&mut f.released, t.released) {
                    f.release(b);
                }
            }
        }
        if done {
            self.chkp = plan.new;
            self.maps = plan.maps;
        } else {
            self.dead_files.extend(plan.dropped);
        }
    }
}

// ----------------------------------------------------------------------
// Recovery
// ----------------------------------------------------------------------

fn recover(g: &mut Inner, dir: &Path) -> PgResult<()> {
    let bad = |what: &str| PgError::new("XX001", format!("invalid {what} in {}", dir.display()));
    let data = fs::read(dir.join("control")).map_err(io_err)?;
    let body = check_crc(&data).ok_or_else(|| bad("control file"))?;
    let mut r = Reader::new(body);
    if r.u32() != Some(CONTROL_MAGIC) {
        return Err(bad("control file"));
    }
    let parse = |r: &mut Reader| -> Option<(u64, u64, u64, u32, BTreeMap<(TreeId, u16), i64>, Vec<TreeId>)> {
        let chkp = r.u64()?;
        let csn = r.u64()?;
        let oxid = r.u64()?;
        let oid = r.u32()?;
        let mut seqs = BTreeMap::new();
        for _ in 0..r.u32()? {
            let t = r.u32()?;
            let c = r.u16()?;
            seqs.insert((t, c), r.u64()? as i64);
        }
        let mut ids = Vec::new();
        for _ in 0..r.u32()? {
            ids.push(r.u32()?);
        }
        Some((chkp, csn, oxid, oid, seqs, ids))
    };
    let (chkp, csn, oxid, oid, seqs, ids) = parse(&mut r).ok_or_else(|| bad("control file"))?;
    if let Some(n) = r.u32() {
        for _ in 0..n {
            let p = (|| Some(((r.u32()?, r.u16()?), SeqVal { last: r.u64()? as i64, log_cnt: r.u64()? as i64, called: r.u8()? != 0 })))();
            let (k, v) = p.ok_or_else(|| bad("control file"))?;
            g.seq_state.insert(k, v);
        }
    }
    let mut map_no = vec![chkp; ids.len()];
    if let Some(n) = r.u32() {
        map_no = (0..n).map(|_| r.u64()).collect::<Option<_>>().filter(|m: &Vec<u64>| m.len() == ids.len()).ok_or_else(|| bad("control file"))?;
    }
    g.chkp = chkp;
    g.last_csn = csn;
    g.next_oxid = oxid;
    g.next_oid = oid;
    g.seqs = seqs;

    for (id, no) in ids.into_iter().zip(map_no) {
        g.maps.insert(id, no);
        let m = fs::read(map_path(dir, id, no)).map_err(io_err)?;
        let body = check_crc(&m).ok_or_else(|| bad("map file"))?;
        let mut r = Reader::new(body);
        let parsed = (|| {
            if r.u32()? != MAP_MAGIC {
                return None;
            }
            let root = r.u32()?;
            let nblocks = r.u32()?;
            let mut used = BTreeSet::new();
            for _ in 0..r.u32()? {
                used.insert(r.u32()?);
            }
            Some((root, nblocks, used))
        })();
        let (root, nblocks, used) = parsed.ok_or_else(|| bad("map file"))?;
        g.bt.open_tree(id, Some(root), nblocks, used)?;
    }

    // redo committed work after the checkpoint
    // (a checkpoint that did not get to its end has begun another file of the
    // log. What is before it was on disk by then)
    let mut logs = vec![(wal_path(dir, chkp), 0)];
    while wal_path(dir, chkp + logs.len() as u64).exists() {
        logs.push((wal_path(dir, chkp + logs.len() as u64), 0));
    }
    for log in &mut logs {
        log.1 = wal::valid_end(&log.0)?;
    }
    for (i, (path, end)) in logs.iter().enumerate() {
        let torn = wal::torn(path, *end)?;
        if torn && logs[i + 1..].iter().any(|l| l.1 > 0) {
            return Err(PgError::new("XX001", format!("invalid record at {end} in {}", path.display())));
        }
        if torn && i + 1 < logs.len() {
            let f = fs::OpenOptions::new().write(true).open(path).map_err(io_err)?;
            f.set_len(*end).and_then(|()| f.sync_all()).map_err(io_err)?;
        }
    }
    // (what a transaction does to a tree after it has dropped it does not
    // matter any more)
    let mut gone: BTreeSet<TreeId> = BTreeSet::new();
    let mut redo = |rec: WalRecord| {
        if let WalRecord::Commit { csn, .. } = &rec {
            g.last_csn = g.last_csn.max(*csn);
        }
        match rec {
            WalRecord::Commit { oxid, ops, .. } | WalRecord::Part { oxid, ops } => {
                g.next_oxid = g.next_oxid.max(oxid + 1);
                for op in ops {
                    let _ = g.room();
                    if g.purge.len() >= 50_000 {
                        g.purge(usize::MAX);
                    }
                    match op {
                        WalOp::CreateTree { tree } => {
                            gone.remove(&tree);
                            gone.remove(&(tree | toast::TOAST));
                            if !g.bt.has_tree(tree) {
                                g.bt.create_tree(tree)?;
                            }
                        }
                        WalOp::DropTree { tree } => {
                            gone.extend([tree, tree | toast::TOAST]);
                            // the checkpoint image may still list the tree:
                            // a crash before the next checkpoint must find
                            // its file and map again
                            let gone = g.drop_trees(tree);
                            g.dead_files.extend(gone.into_iter().map(|(_, p)| p));
                        }
                        WalOp::Put { tree, .. } | WalOp::Delete { tree, .. } if gone.contains(&tree) => {}
                        WalOp::Put { tree, .. } | WalOp::Delete { tree, .. } if tree & toast::TOAST == 0 && !g.bt.has_tree(tree) => {
                            return Err(PgError::new("XX001", format!("the WAL changes the rows of tree {tree}, which does not exist")));
                        }
                        // (none of its values was ever large, as far as this
                        // log and the last checkpoint know)
                        WalOp::Delete { tree, .. } if !g.bt.has_tree(tree) => {}
                        WalOp::Put { tree, key, row } => {
                            // (nothing says that a TOAST tree is made)
                            if tree & toast::TOAST != 0 && !g.bt.has_tree(tree) {
                                g.bt.create_tree(tree)?;
                            }
                            let l = g.bt.locate(tree, &key)?;
                            match l.pos {
                                Ok(i) => g.bt.replace(l.leaf, i, LeafTuple::new(key.clone(), TupleHdr::frozen(), row)),
                                Err(_) => g.bt.insert(tree, LeafTuple::new(key.clone(), TupleHdr::frozen(), row), &|_| false)?,
                            }
                            g.bt.refit(tree, &key, &|_| false)?;
                        }
                        WalOp::Delete { tree, key } => {
                            g.bt.remove(tree, &key)?;
                            g.purge.push_back((tree, key));
                        }
                    }
                }
            }
            WalRecord::Seq { tree, col, value } => {
                let e = g.seqs.entry((tree, col)).or_insert(0);
                *e = (*e).max(value);
            }
            WalRecord::Oid { next } => g.next_oid = g.next_oid.max(next),
            // records are in the order the states were set
            WalRecord::SeqSet { tree, col, last, log_cnt, called } => {
                g.seq_state.insert((tree, col), SeqVal { last, log_cnt, called });
            }
        }
        Ok(())
    };
    for (path, end) in &logs {
        wal::replay(path, *end, &mut redo)?;
    }
    while g.purge(usize::MAX) {}
    let (path, end) = logs.last().expect("there is one");
    g.wal_no = chkp + logs.len() as u64 - 1;
    let mut w = WalWriter::open(path, *end, 0)?;
    w.sync = g.opts.sync_commit;
    g.synced.begin(w.end());
    g.wal = Some(w);
    Ok(())
}

#[cfg(test)]
thread_local! {
    /// for the tests: so many more blocks can be written; u32::MAX: one could
    /// not
    static FAIL_AFTER: Cell<Option<u32>> = const { Cell::new(None) };
}

/// (Called before each write that a test may want to fail)
#[cfg(test)]
fn may_write() -> PgResult<()> {
    FAIL_AFTER.with(|f| match f.get() {
        Some(0 | u32::MAX) => {
            f.set(Some(u32::MAX));
            Err(PgError::new("53100", "no space left"))
        }
        n => {
            f.set(n.map(|n| n - 1));
            Ok(())
        }
    })
}

#[cfg(test)]
mod tests;

pub use codec::KeyRange;
