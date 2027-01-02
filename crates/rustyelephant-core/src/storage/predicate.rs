//! Serializable Snapshot Isolation (storage/lmgr/predicate.c, and
//! README-SSI there): what serializable transactions have read, and which of
//! them has read what another one has changed since (a rw-conflict, from the
//! reader "out" to the writer, which has it "in"). A transaction with
//! conflicts in and out (a pivot) may be part of a circle, in which nobody
//! came first; one of those is cancelled.
//!
//! The rules are PostgreSQL's. What the locks are on is not: PostgreSQL
//! locks rows, pages of tables and indexes, and whole relations. Trees have
//! other pages here, and tables are in the order of their keys, so a scan
//! locks the range of keys it reads, with the conditions it has on them.
//! This finds the same dangers, and fewer that are none: rows that merely
//! share a page do not conflict. A transaction with many locks on a tree
//! has one for all of it instead, as there.
//!
//! All of this is behind the storage's own lock.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use super::codec::{self, KeyRange};
use super::{Key, Oxid, TreeId};
use crate::error::{PgError, PgResult, code};
use crate::types::Datum;
use std::cmp::Ordering;
use crate::fast::HashMap;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// SerCommitSeqNo
pub type Seq = u64;
/// A SERIALIZABLEXACT. 0 is OldCommittedSxact: what is left of those that
/// were summarized
pub type Id = u64;
const OLD: Id = 0;

/// max_pred_locks_per_relation is -2 by default: a relation can have half of
/// max_pred_locks_per_transaction (64) locks on pages. Ranges are what
/// pages are there
const MOST_RANGES: usize = 31;
/// (and pages have that many rows, or so)
const MOST_POINTS: usize = 10_000;
/// So many transactions are kept that have ended while others still run
/// that overlap them; PostgreSQL has room for 10 for each connection
const MOST_FINISHED: usize = if cfg!(test) { 6 } else { 4000 };

/// The flags of a SERIALIZABLEXACT (SXACT_FLAG_...)
#[derive(Debug, Default)]
struct Xact {
    committed: bool,
    prepared: bool,
    doomed: bool,
    read_only: bool,
    /// it committed with a conflict out to one that had committed before
    conflict_out: bool,
    deferrable_waiting: bool,
    ro_safe: bool,
    ro_unsafe: bool,
    summary_conflict_in: bool,
    summary_conflict_out: bool,
    /// declared READ ONLY when it began
    declared_read_only: bool,
    /// MyXactDidWrite
    did_write: bool,

    pid: i32,
    oxid: Oxid,
    prepare_seq: Seq,
    commit_seq: Seq,
    last_commit_before_snapshot: Seq,
    earliest_out_conflict_commit: Seq,
    /// those that have changed what this one has read
    out_conflicts: Vec<Id>,
    /// those that have read what this one has changed
    in_conflicts: Vec<Id>,
    /// of a read-only one: those that could make its snapshot unsafe; of
    /// the others: the read-only ones they are that for
    possible_unsafe: Vec<Id>,
    /// its locks, by tree
    locks: HashMap<TreeId, Mine>,
}

#[derive(Debug, Default)]
struct Mine {
    whole: bool,
    points: BTreeSet<Point>,
    ranges: usize,
}

/// A key, or the first columns of one: all rows that begin with it
#[derive(Debug, Clone)]
struct Point(Key);
impl Ord for Point {
    fn cmp(&self, o: &Self) -> Ordering {
        codec::cmp_keys(&self.0, &o.0)
    }
}
impl PartialOrd for Point {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}
impl PartialEq for Point {
    fn eq(&self, o: &Self) -> bool {
        self.cmp(o) == Ordering::Equal
    }
}
impl Eq for Point {}

/// Who has a lock; for OLD, when the last of those committed
#[derive(Debug, Clone, Copy)]
struct Holder {
    id: Id,
    seq: Seq,
}

/// The locks on a tree
#[derive(Debug, Default)]
struct Locks {
    whole: Vec<Holder>,
    points: BTreeMap<Point, Vec<Holder>>,
    /// how many columns the points have
    lengths: BTreeSet<usize>,
    ranges: Vec<(KeyRange, Holder)>,
}

impl Locks {
    fn is_empty(&self) -> bool {
        self.whole.is_empty() && self.points.is_empty() && self.ranges.is_empty()
    }
}

fn add(list: &mut Vec<Holder>, h: Holder) {
    match list.iter_mut().find(|x| x.id == h.id) {
        Some(x) => x.seq = x.seq.max(h.seq),
        None => list.push(h),
    }
}

/// PredXactList, and the hash tables
#[derive(Debug, Default)]
pub struct Predicates {
    xacts: HashMap<Id, Xact>,
    /// those that have not ended
    running: BTreeSet<Id>,
    /// SerializableXidHash
    by_oxid: HashMap<Oxid, Id>,
    last_id: Id,
    /// LastSxactCommitSeqNo
    last_seq: Seq,
    /// WritableSxactCount
    writable: usize,
    /// CanPartialClearThrough, HavePartialClearedThrough
    can_clear: Seq,
    have_cleared: Seq,
    /// FinishedSerializableTransactions, in the order of their commits
    finished: VecDeque<Id>,
    trees: HashMap<TreeId, Locks>,
    /// the pg_serial SLRU: of summarized transactions that wrote, the first
    /// commit they have a conflict out to
    serial: BTreeMap<Oxid, Option<Seq>>,
    /// where snapshots of serializable transactions are in the order of the
    /// commits, for those that import them
    snapshots: HashMap<Oxid, (Seq, bool)>,
}

/// A lock for pg_locks
pub struct Shown {
    pub tree: TreeId,
    pub pid: i32,
    /// "relation", "page" or "tuple"
    pub kind: &'static str,
    pub page: Option<i32>,
    pub tuple: Option<i16>,
}

const MESSAGE: &str = "could not serialize access due to read/write dependencies among transactions";

fn failure(reason: &str) -> PgError {
    PgError::new(code::SERIALIZATION_FAILURE, MESSAGE).with_detail(format!("Reason code: Canceled {reason}.")).with_hint("The transaction might succeed if retried.")
}

/// Is it one of these errors? Then nothing starts over by itself: the client
/// is told, as by PostgreSQL
pub fn is_failure(e: &PgError) -> bool {
    e.sqlstate == code::SERIALIZATION_FAILURE && e.message == MESSAGE
}

impl Predicates {
    fn x(&mut self, id: Id) -> &mut Xact {
        self.xacts.entry(id).or_default()
    }

    fn see(&self, id: Id) -> &Xact {
        &self.xacts[&id]
    }

    /// GetSerializableTransactionSnapshotInt(). None: the transaction needs
    /// no tracking. `at`: for an imported snapshot, where that is
    pub fn begin(&mut self, oxid: Oxid, pid: i32, read_only: bool, at: Option<Seq>) -> Option<Id> {
        let at = at.unwrap_or(self.last_seq);
        self.snapshots.insert(oxid, (at, read_only));
        if read_only && self.writable == 0 {
            return None;
        }
        let mut x = Xact { pid, oxid, last_commit_before_snapshot: at, read_only, declared_read_only: read_only, ..Default::default() };
        let id = self.last_id + 1;
        if read_only {
            x.possible_unsafe = self.running.iter().copied().filter(|o| !self.see(*o).doomed && !self.see(*o).read_only).collect();
            if x.possible_unsafe.is_empty() {
                return None;
            }
            for o in &x.possible_unsafe {
                self.xacts.get_mut(o).expect("just seen").possible_unsafe.push(id);
            }
        } else {
            self.writable += 1;
        }
        self.last_id = id;
        self.xacts.insert(id, x);
        self.running.insert(id);
        self.by_oxid.insert(oxid, id);
        while self.finished.len() > MOST_FINISHED {
            self.summarize();
        }
        Some(id)
    }

    /// Where the snapshot of a running transaction is, and is that read-only?
    pub fn snapshot_of(&self, oxid: Oxid) -> Option<(Seq, bool)> {
        self.snapshots.get(&oxid).copied()
    }

    /// GetSafeSnapshot() waits: Some(safe) when it is known
    pub fn wait_safe(&mut self, id: Id) -> Option<bool> {
        let x = self.x(id);
        x.deferrable_waiting = !(x.possible_unsafe.is_empty() || x.ro_unsafe);
        (!x.deferrable_waiting).then_some(!x.ro_unsafe)
    }

    /// CheckForSerializableConflictOutNeeded(): another transaction may have
    /// decided that this one has to fail
    pub fn may_read(&self, me: Id) -> PgResult<()> {
        if self.see(me).doomed { Err(failure("on identification as a pivot, during conflict out checking")) } else { Ok(()) }
    }

    /// GetSafeSnapshotBlockingPids()
    pub fn safe_snapshot_blockers(&self, pid: i32) -> Vec<i32> {
        let Some(x) = self.running.iter().map(|x| self.see(*x)).find(|x| x.pid == pid && x.deferrable_waiting) else { return vec![] };
        x.possible_unsafe.iter().map(|o| self.see(*o).pid).collect()
    }

    /// A read-only transaction whose snapshot has turned out to be safe
    pub fn is_safe(&self, id: Id) -> bool {
        self.xacts.get(&id).is_none_or(|x| x.ro_safe)
    }

    // ------------------------------------------------------------------
    // Locks
    // ------------------------------------------------------------------

    fn has_whole(&self, id: Id, tree: TreeId) -> bool {
        self.see(id).locks.get(&tree).is_some_and(|m| m.whole)
    }

    /// PredicateLockRelation()
    pub fn lock_tree(&mut self, id: Id, tree: TreeId) {
        if !self.has_whole(id, tree) {
            self.lock_whole(Holder { id, seq: 0 }, tree);
        }
    }

    fn lock_whole(&mut self, h: Holder, tree: TreeId) {
        // DeleteChildTargetLocks()
        self.unlock(h.id, tree);
        add(&mut self.trees.entry(tree).or_default().whole, h);
        self.x(h.id).locks.insert(tree, Mine { whole: true, ..Default::default() });
    }

    /// PredicateLockTID(): a row that was looked for by its key
    pub fn lock_key(&mut self, id: Id, tree: TreeId, key: &[Datum]) {
        if !self.has_whole(id, tree) {
            self.lock_point(Holder { id, seq: 0 }, tree, Point(key.to_vec()));
        }
    }

    fn lock_point(&mut self, h: Holder, tree: TreeId, p: Point) {
        let m = self.x(h.id).locks.entry(tree).or_default();
        if !m.points.insert(p.clone()) && h.id != OLD {
            return;
        }
        // CheckAndPromotePredicateLockRequest()
        if m.points.len() > MOST_POINTS {
            return self.lock_whole(h, tree);
        }
        let l = self.trees.entry(tree).or_default();
        l.lengths.insert(p.0.len());
        add(l.points.entry(p).or_default(), h);
    }

    /// PredicateLockPage(): the keys that a scan of an index has gone
    /// through, those that are not there included
    pub fn lock_range(&mut self, id: Id, tree: TreeId, range: KeyRange) {
        if self.has_whole(id, tree) {
            return;
        }
        if range.lo.is_none() && range.hi.is_none() && range.checks.is_empty() && range.search.is_empty() {
            return self.lock_whole(Holder { id, seq: 0 }, tree);
        }
        if let (Some((lo, true)), Some((hi, true))) = (&range.lo, &range.hi)
            && range.checks.is_empty()
            && range.search.is_empty()
            && codec::cmp_keys(lo, hi) == Ordering::Equal
        {
            return self.lock_point(Holder { id, seq: 0 }, tree, Point(lo.clone()));
        }
        // the next part of a scan
        if let Some(l) = self.trees.get_mut(&tree) {
            let same = |a: &Option<(Key, bool)>, b: &Option<(Key, bool)>| matches!((a, b), (Some((x, i)), Some((y, j))) if i != j && codec::cmp_keys(x, y) == Ordering::Equal);
            for (r, _) in l.ranges.iter_mut().filter(|r| r.1.id == id) {
                if r.checks != range.checks || r.search != range.search {
                    continue;
                }
                if r.lo == range.lo && r.hi == range.hi {
                    return;
                }
                if same(&r.hi, &range.lo) {
                    r.hi = range.hi;
                    return;
                }
                if same(&r.lo, &range.hi) {
                    r.lo = range.lo;
                    return;
                }
            }
        }
        self.add_range(Holder { id, seq: 0 }, tree, range);
    }

    fn add_range(&mut self, h: Holder, tree: TreeId, range: KeyRange) {
        let m = self.x(h.id).locks.entry(tree).or_default();
        m.ranges += 1;
        if m.ranges > MOST_RANGES {
            return self.lock_whole(h, tree);
        }
        self.trees.entry(tree).or_default().ranges.push((range, h));
    }

    /// Forget the locks on a tree
    fn unlock(&mut self, id: Id, tree: TreeId) {
        let Some(m) = self.xacts.get_mut(&id).and_then(|x| x.locks.remove(&tree)) else { return };
        let Some(l) = self.trees.get_mut(&tree) else { return };
        if m.whole {
            l.whole.retain(|h| h.id != id);
        }
        for p in m.points {
            if let Some(list) = l.points.get_mut(&p) {
                list.retain(|h| h.id != id);
                if list.is_empty() {
                    l.points.remove(&p);
                }
            }
        }
        if m.ranges > 0 {
            l.ranges.retain(|r| r.1.id != id);
        }
        if l.is_empty() {
            self.trees.remove(&tree);
        }
    }

    fn unlock_all(&mut self, id: Id) {
        for t in self.see(id).locks.keys().copied().collect::<Vec<_>>() {
            self.unlock(id, t);
        }
    }

    /// Who has a lock that covers a key
    fn holders(&self, tree: TreeId, key: Option<&[Datum]>) -> Vec<Holder> {
        let Some(l) = self.trees.get(&tree) else { return vec![] };
        let mut out = l.whole.clone();
        match key {
            Some(key) => {
                for &n in l.lengths.iter().filter(|n| **n <= key.len()) {
                    for h in l.points.get(&Point(key[..n].to_vec())).into_iter().flatten() {
                        add(&mut out, *h);
                    }
                }
                for (r, h) in &l.ranges {
                    if r.contains(key) {
                        add(&mut out, *h);
                    }
                }
            }
            None => l.points.values().flatten().chain(l.ranges.iter().map(|r| &r.1)).for_each(|h| add(&mut out, *h)),
        }
        out
    }

    /// TransferPredicateLocksToHeapRelation(): all locks on a tree that goes,
    /// or gets other keys, are on all of a table then
    pub fn transfer(&mut self, from: TreeId, to: TreeId) {
        for h in self.holders(from, None) {
            self.unlock(h.id, from);
            if h.id == OLD || !self.has_whole(h.id, to) {
                self.lock_whole(h, to);
            }
        }
    }

    /// GetPredicateLockStatusData()
    pub fn list(&self) -> Vec<Shown> {
        let mut out = vec![];
        for (tree, l) in &self.trees {
            let pid = |h: &Holder| self.see(h.id).pid;
            out.extend(l.whole.iter().map(|h| Shown { tree: *tree, pid: pid(h), kind: "relation", page: None, tuple: None }));
            out.extend(l.ranges.iter().enumerate().map(|(i, (_, h))| Shown { tree: *tree, pid: pid(h), kind: "page", page: Some(i as i32), tuple: None }));
            out.extend(l.points.values().enumerate().flat_map(|(i, l)| l.iter().map(move |h| (i, h))).map(|(i, h)| Shown { tree: *tree, pid: pid(h), kind: "tuple", page: Some((i / 1000) as i32), tuple: Some((i % 1000 + 1) as i16) }));
        }
        out
    }

    // ------------------------------------------------------------------
    // Conflicts
    // ------------------------------------------------------------------

    /// RWConflictExists()
    fn exists(&self, reader: Id, writer: Id) -> bool {
        let r = self.see(reader);
        !r.doomed && !self.see(writer).doomed && r.out_conflicts.contains(&writer)
    }

    /// CheckForSerializableConflictOut(): `me` has met a version of a row
    /// that it does not see, which `writer` made
    pub fn conflict_out(&mut self, me: Id, writer: Oxid) -> PgResult<()> {
        if self.see(me).doomed {
            return Err(failure("on identification as a pivot, during conflict out checking"));
        }
        let Some(&w) = self.by_oxid.get(&writer) else {
            // one that was summarized
            if let Some(first) = self.serial.get(&writer).copied() {
                let x = self.see(me);
                if first.is_some_and(|c| !x.read_only || c <= x.last_commit_before_snapshot) {
                    return Err(failure(&format!("on conflict out to old pivot {writer}")));
                }
                if x.summary_conflict_in || !x.in_conflicts.is_empty() {
                    return Err(failure(&format!("on identification as a pivot, with conflict out to old committed transaction {writer}")));
                }
                self.x(me).summary_conflict_out = true;
            }
            return Ok(());
        };
        if w == me || self.see(w).doomed {
            return Ok(());
        }
        if self.see(w).summary_conflict_out {
            if !self.see(w).prepared {
                self.x(w).doomed = true;
                return Ok(());
            }
            return Err(failure("on conflict out to old pivot"));
        }
        // a read-only transaction only minds a writer that has a conflict
        // out to one that committed before the reader's snapshot
        let (m, x) = (self.see(me), self.see(w));
        if m.read_only && x.committed && (!x.conflict_out || m.last_commit_before_snapshot < x.earliest_out_conflict_commit) {
            return Ok(());
        }
        if self.exists(me, w) {
            return Ok(());
        }
        self.flag(me, w, me)
    }

    /// CheckForSerializableConflictIn(): `me` is about to change a row, or an
    /// entry of an index. None: all of the tree
    /// (CheckTableForSerializableConflictIn())
    ///
    /// `over` wrote the version that is replaced. Who has a conflict out to
    /// it has read an older one, and not this. (The locks of PostgreSQL are
    /// on versions, except those on a whole table.) A cycle through this
    /// conflict goes through that one too
    pub fn conflict_in(&mut self, me: Id, tree: TreeId, key: Option<&[Datum]>, over: Option<Oxid>) -> PgResult<()> {
        if self.see(me).doomed {
            return Err(failure("on identification as a pivot, during conflict in checking"));
        }
        self.x(me).did_write = true;
        let since = self.see(me).last_commit_before_snapshot;
        let over = over.and_then(|o| self.by_oxid.get(&o)).copied();
        for h in self.holders(tree, key) {
            if h.id == me {
                continue;
            }
            if h.id != OLD
                && let Some(o) = over
                && o != h.id
                && self.exists(h.id, o)
                && !self.has_whole(h.id, tree)
            {
                continue;
            }
            if h.id == OLD {
                if h.seq > since && !self.see(me).summary_conflict_in {
                    self.check(OLD, me, me)?;
                    self.x(me).summary_conflict_in = true;
                }
                continue;
            }
            let r = self.see(h.id);
            // (one that committed before the snapshot is no danger)
            if !r.doomed && (!r.committed || r.commit_seq > since) && !self.exists(h.id, me) {
                self.flag(h.id, me, me)?;
            }
        }
        Ok(())
    }

    /// FlagRWConflict()
    fn flag(&mut self, reader: Id, writer: Id, me: Id) -> PgResult<()> {
        self.check(reader, writer, me)?;
        self.x(reader).out_conflicts.push(writer);
        self.x(writer).in_conflicts.push(reader);
        Ok(())
    }

    /// OnConflict_CheckForSerializationFailure(): is there a dangerous
    /// structure with this conflict, whose last transaction committed first?
    fn check(&mut self, reader: Id, writer: Id, me: Id) -> PgResult<()> {
        let (r, w) = (self.x(reader).view(), self.see(writer));
        // the writer is a pivot, and has committed
        let mut failed = w.committed && (w.conflict_out || w.summary_conflict_out);
        // the writer is a pivot, whose conflict out has committed
        failed |= w.summary_conflict_out
            || w.out_conflicts.iter().any(|t2| {
                let t2 = self.see(*t2);
                t2.prepared && (!r.committed || t2.prepare_seq <= r.commit_seq) && (!w.committed || t2.prepare_seq <= w.commit_seq) && (!r.read_only || t2.prepare_seq <= r.last_commit_before_snapshot)
            });
        // the reader is a pivot, and the writer is its conflict out
        if !failed && w.prepared && !r.read_only {
            failed = r.summary_conflict_in
                || self.see(reader).in_conflicts.iter().any(|t0| {
                    let t0 = self.see(*t0);
                    !t0.doomed && (!t0.committed || t0.commit_seq >= w.prepare_seq) && (!t0.read_only || t0.last_commit_before_snapshot >= w.prepare_seq)
                });
        }
        if !failed {
            return Ok(());
        }
        if me == writer {
            return Err(failure("on identification as a pivot, during write"));
        }
        if w.prepared {
            return Err(failure(&format!("on conflict out to pivot {}, during read", w.oxid)));
        }
        // the other one finds out when it goes on
        self.x(writer).doomed = true;
        Ok(())
    }

    /// PreCommit_CheckForSerializationFailure()
    pub fn before_commit(&mut self, me: Id) -> PgResult<()> {
        if self.see(me).doomed {
            return Err(failure("on identification as a pivot, during commit attempt"));
        }
        for near in self.see(me).in_conflicts.clone() {
            let n = self.see(near);
            if n.committed || n.doomed {
                continue;
            }
            let far = n.in_conflicts.iter().any(|f| {
                let x = self.see(*f);
                *f == me || (!x.committed && !x.read_only && !x.doomed)
            });
            if far {
                if n.prepared {
                    return Err(failure("on commit attempt with conflict in from prepared pivot"));
                }
                self.x(near).doomed = true;
            }
        }
        self.last_seq += 1;
        let seq = self.last_seq;
        let x = self.x(me);
        x.prepare_seq = seq;
        x.prepared = true;
        Ok(())
    }

    // ------------------------------------------------------------------
    // The end of a transaction
    // ------------------------------------------------------------------

    fn drop_conflict(&mut self, reader: Id, writer: Id) {
        self.x(reader).out_conflicts.retain(|x| *x != writer);
        self.x(writer).in_conflicts.retain(|x| *x != reader);
    }

    /// The transaction is not serializable, or was not tracked
    pub fn forget_snapshot(&mut self, oxid: Oxid) {
        self.snapshots.remove(&oxid);
    }

    /// ReleasePredicateLocks(). Without `commit`: it is undone, or it is
    /// known to be safe and needs no more tracking
    pub fn release(&mut self, me: Id, commit: bool) {
        if !self.xacts.contains_key(&me) {
            return;
        }
        if commit {
            self.last_seq += 1;
            let seq = self.last_seq;
            let x = self.x(me);
            x.committed = true;
            x.commit_seq = seq;
            // one that has written nothing is as good as read-only
            x.read_only |= !x.did_write;
        } else {
            let x = self.x(me);
            x.doomed = true;
            x.prepared = false;
        }
        self.running.remove(&me);
        let declared = self.see(me).declared_read_only;
        if declared {
            for o in std::mem::take(&mut self.x(me).possible_unsafe) {
                self.x(o).possible_unsafe.retain(|x| *x != me);
            }
        } else {
            self.writable -= 1;
            if self.writable == 0 {
                self.can_clear = self.last_seq;
            }
        }
        let wrote = commit && !self.see(me).read_only;
        if wrote && self.see(me).summary_conflict_out {
            let x = self.x(me);
            x.earliest_out_conflict_commit = 1;
            x.conflict_out = true;
        }
        for o in self.see(me).out_conflicts.clone() {
            let (done, prepared, since) = {
                let w = self.see(o);
                (w.committed, w.prepare_seq, w.last_commit_before_snapshot)
            };
            if wrote && done {
                let x = self.x(me);
                if !x.conflict_out || prepared < x.earliest_out_conflict_commit {
                    x.earliest_out_conflict_commit = prepared;
                }
                x.conflict_out = true;
            }
            if !commit || done || since >= self.last_seq {
                self.drop_conflict(me, o);
            }
        }
        for o in self.see(me).in_conflicts.clone() {
            let r = self.see(o);
            if !commit || r.committed || r.read_only {
                self.drop_conflict(o, me);
            }
        }
        // what this means for the snapshots of read-only transactions
        if !declared {
            for ro in std::mem::take(&mut self.x(me).possible_unsafe) {
                let x = self.see(me);
                let unsafe_ = commit && x.did_write && x.conflict_out && x.earliest_out_conflict_commit <= self.see(ro).last_commit_before_snapshot;
                self.x(ro).possible_unsafe.retain(|x| *x != me);
                if unsafe_ {
                    // FlagSxactUnsafe()
                    self.x(ro).ro_unsafe = true;
                    for o in std::mem::take(&mut self.x(ro).possible_unsafe) {
                        self.x(o).possible_unsafe.retain(|x| *x != ro);
                    }
                } else if self.see(ro).possible_unsafe.is_empty() && !self.see(ro).ro_unsafe {
                    self.x(ro).ro_safe = true;
                }
            }
        }
        if commit {
            self.finished.push_back(me);
        } else {
            self.release_one(me, false, false);
        }
        self.clear_old();
    }

    /// ClearOldPredicateLocks(): those that no running one overlaps
    fn clear_old(&mut self) {
        let oldest = self.running.iter().map(|x| self.see(*x).last_commit_before_snapshot).min();
        let mut i = 0;
        while let Some(&f) = self.finished.get(i) {
            let (seq, read_only) = (self.see(f).commit_seq, self.see(f).read_only);
            if oldest.is_none_or(|o| seq <= o) {
                self.finished.remove(i);
                self.release_one(f, false, false);
            } else if seq > self.have_cleared && seq <= self.can_clear {
                // nobody is left who could write what it has read
                self.have_cleared = seq;
                if read_only {
                    self.finished.remove(i);
                    self.release_one(f, false, false);
                } else {
                    self.release_one(f, true, false);
                    i += 1;
                }
            } else if seq <= self.have_cleared && self.can_clear > self.have_cleared {
                i += 1;
            } else {
                break;
            }
        }
        // the summarized ones
        let can_clear = self.can_clear;
        let gone = |seq: Seq| oldest.is_none_or(|o| seq <= o) || seq <= can_clear;
        if self.xacts.get(&OLD).is_some_and(|x| !x.locks.is_empty()) {
            let trees: Vec<TreeId> = self.see(OLD).locks.keys().copied().collect();
            for t in trees {
                if self.trees.get(&t).is_some_and(|l| l.whole.iter().chain(l.points.values().flatten()).chain(l.ranges.iter().map(|r| &r.1)).all(|h| h.id != OLD || gone(h.seq))) {
                    self.unlock(OLD, t);
                }
            }
        }
        if oldest.is_none() {
            self.serial.clear();
        }
    }

    /// ReleaseOneSerializableXact(). `partial`: only its locks and conflicts
    /// in; `summarize`: OLD takes them over
    fn release_one(&mut self, id: Id, partial: bool, summarize: bool) {
        if summarize {
            let seq = self.see(id).commit_seq;
            let h = Holder { id: OLD, seq };
            let old = self.x(OLD);
            (old.committed, old.commit_seq) = (true, Seq::MAX);
            for (tree, m) in std::mem::take(&mut self.x(id).locks) {
                let ranges: Vec<KeyRange> = self.trees.get(&tree).into_iter().flat_map(|l| &l.ranges).filter(|r| r.1.id == id).map(|r| r.0.clone()).collect();
                let points = m.points.clone();
                let whole = m.whole;
                self.x(id).locks.insert(tree, m);
                self.unlock(id, tree);
                if whole || self.has_whole(OLD, tree) {
                    self.lock_whole_old(h, tree);
                    continue;
                }
                for p in points {
                    self.lock_old(h, tree, |s| s.lock_point(h, tree, p));
                }
                for r in ranges {
                    self.lock_old(h, tree, |s| s.add_range(h, tree, r));
                }
            }
        } else {
            self.unlock_all(id);
        }
        if !partial {
            for w in self.see(id).out_conflicts.clone() {
                self.x(w).summary_conflict_in |= summarize;
                self.drop_conflict(id, w);
            }
        }
        for r in self.see(id).in_conflicts.clone() {
            self.x(r).summary_conflict_out |= summarize;
            self.drop_conflict(r, id);
        }
        if !partial && let Some(x) = self.xacts.remove(&id) {
            self.by_oxid.remove(&x.oxid);
        }
    }

    /// (a lock of OLD on a whole tree replaces those it had, the latest of
    /// which counts)
    fn lock_whole_old(&mut self, h: Holder, tree: TreeId) {
        let seq = self.holders(tree, None).iter().filter(|x| x.id == OLD).map(|x| x.seq).fold(h.seq, Seq::max);
        self.lock_whole(Holder { id: OLD, seq }, tree);
    }

    fn lock_old(&mut self, h: Holder, tree: TreeId, f: impl FnOnce(&mut Self)) {
        if self.has_whole(OLD, tree) {
            return self.lock_whole_old(h, tree);
        }
        let before = self.holders(tree, None).iter().filter(|x| x.id == OLD).map(|x| x.seq).fold(h.seq, Seq::max);
        f(self);
        if self.has_whole(OLD, tree) {
            self.lock_whole(Holder { id: OLD, seq: before }, tree);
        }
    }

    /// SummarizeOldestCommittedSxact()
    fn summarize(&mut self) {
        let Some(id) = self.finished.pop_front() else { return };
        let x = self.see(id);
        if !x.read_only {
            // SerialAdd()
            let first = x.conflict_out.then_some(x.earliest_out_conflict_commit);
            let oxid = x.oxid;
            self.serial.insert(oxid, first);
        }
        self.release_one(id, false, true);
    }

    #[cfg(test)]
    fn is_idle(&self) -> bool {
        self.trees.is_empty() && self.xacts.keys().all(|k| *k == OLD) && self.finished.is_empty() && self.by_oxid.is_empty() && self.serial.is_empty()
    }
}

/// What check() asks about the reader
struct View {
    committed: bool,
    read_only: bool,
    summary_conflict_in: bool,
    commit_seq: Seq,
    last_commit_before_snapshot: Seq,
}

impl Xact {
    fn view(&self) -> View {
        View { committed: self.committed, read_only: self.read_only, summary_conflict_in: self.summary_conflict_in, commit_seq: self.commit_seq, last_commit_before_snapshot: self.last_commit_before_snapshot }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn k(n: i32) -> Vec<Datum> {
        vec![Datum::Int4(n)]
    }

    fn range(a: i32, b: i32) -> KeyRange {
        KeyRange { lo: Some((k(a), true)), hi: Some((k(b), true)), ..Default::default() }
    }

    #[test]
    fn write_skew() {
        for by_range in [false, true] {
            let mut p = Predicates::default();
            let (a, b) = (p.begin(1, 1, false, None).unwrap(), p.begin(2, 2, false, None).unwrap());
            for x in [a, b] {
                if by_range { p.lock_range(x, 9, range(1, 5)) } else { p.lock_tree(x, 9) }
            }
            p.conflict_in(a, 9, Some(&k(1)), None).unwrap();
            p.conflict_in(b, 9, Some(&k(2)), None).unwrap();
            p.before_commit(a).unwrap();
            p.release(a, true);
            assert!(p.before_commit(b).is_err());
            p.release(b, false);
            assert!(p.is_idle());
        }
    }

    #[test]
    fn other_keys_do_not_conflict() {
        let mut p = Predicates::default();
        let (a, b) = (p.begin(1, 1, false, None).unwrap(), p.begin(2, 2, false, None).unwrap());
        p.lock_range(a, 9, range(1, 5));
        p.lock_range(b, 9, range(6, 9));
        p.lock_key(b, 9, &k(20));
        p.conflict_in(a, 9, Some(&k(3)), None).unwrap();
        p.conflict_in(b, 9, Some(&k(7)), None).unwrap();
        for x in [a, b] {
            p.before_commit(x).unwrap();
            p.release(x, true);
        }
        assert!(p.is_idle());
    }

    #[test]
    fn parts_of_a_scan_are_one_range() {
        let mut p = Predicates::default();
        let a = p.begin(1, 1, false, None).unwrap();
        for i in 0..500 {
            p.lock_range(a, 9, KeyRange { lo: Some((k(i * 10), false)), hi: Some((k(i * 10 + 10), true)), ..Default::default() });
        }
        assert_eq!(p.trees[&9].ranges.len(), 1);
        for i in 0..40 {
            p.lock_range(a, 8, range(i * 10, i * 10 + 3));
        }
        assert!(p.has_whole(a, 8));
        p.release(a, false);
        assert!(p.is_idle());
    }

    #[test]
    fn summaries_keep_the_danger() {
        let mut p = Predicates::default();
        // it runs all the time, and has read what the first of many wrote
        let long = p.begin(1, 1, false, None).unwrap();
        for i in 0..50 {
            let x = p.begin(100 + i, 2, false, None).unwrap();
            p.lock_key(x, 9, &k(500 + i as i32));
            p.conflict_in(x, 9, Some(&k(i as i32)), None).unwrap();
            p.before_commit(x).unwrap();
            p.release(x, true);
        }
        assert!(p.finished.len() <= MOST_FINISHED + 1 && !p.serial.is_empty());
        // a conflict out to one that is only a summary, and one in
        p.conflict_out(long, 100).unwrap();
        assert!(p.conflict_in(long, 9, Some(&k(500)), None).is_err());
        p.release(long, false);
        assert!(p.is_idle());
    }

    #[test]
    fn safe_snapshots() {
        let mut p = Predicates::default();
        assert!(p.begin(1, 1, true, None).is_none());
        let w = p.begin(2, 2, false, None).unwrap();
        let r = p.begin(3, 3, true, None).unwrap();
        assert_eq!(p.wait_safe(r), None);
        assert_eq!(p.safe_snapshot_blockers(3), vec![2]);
        p.before_commit(w).unwrap();
        p.release(w, true);
        assert_eq!(p.wait_safe(r), Some(true));
        p.release(r, false);
        assert!(p.is_idle());
    }
}
