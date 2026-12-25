//! Table and advisory locks: the lock table of storage/lmgr/lock.c with its
//! modes, conflicts and wait queues. A lock belongs to a session, named by
//! its pid, and lasts until the transaction ends or, for the session-level
//! advisory locks, until it is given back.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use super::TreeId;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum LockMode {
    AccessShare = 1,
    RowShare,
    RowExclusive,
    ShareUpdateExclusive,
    Share,
    ShareRowExclusive,
    Exclusive,
    AccessExclusive,
}

use LockMode::*;

impl LockMode {
    /// LockConflicts[]
    fn conflicts(self) -> u16 {
        let bits = |l: &[LockMode]| l.iter().map(|m| m.bit()).sum();
        match self {
            AccessShare => bits(&[AccessExclusive]),
            RowShare => bits(&[Exclusive, AccessExclusive]),
            RowExclusive => bits(&[Share, ShareRowExclusive, Exclusive, AccessExclusive]),
            ShareUpdateExclusive => bits(&[ShareUpdateExclusive, Share, ShareRowExclusive, Exclusive, AccessExclusive]),
            Share => bits(&[RowExclusive, ShareUpdateExclusive, ShareRowExclusive, Exclusive, AccessExclusive]),
            ShareRowExclusive => bits(&[RowExclusive, ShareUpdateExclusive, Share, ShareRowExclusive, Exclusive, AccessExclusive]),
            Exclusive => bits(&[RowShare, RowExclusive, ShareUpdateExclusive, Share, ShareRowExclusive, Exclusive, AccessExclusive]),
            AccessExclusive => bits(&[AccessShare, RowShare, RowExclusive, ShareUpdateExclusive, Share, ShareRowExclusive, Exclusive, AccessExclusive]),
        }
    }

    pub(super) fn bit(self) -> u16 {
        1 << self as u16
    }

    /// lock_mode_names[]
    pub fn name(self) -> &'static str {
        match self {
            AccessShare => "AccessShareLock",
            RowShare => "RowShareLock",
            RowExclusive => "RowExclusiveLock",
            ShareUpdateExclusive => "ShareUpdateExclusiveLock",
            Share => "ShareLock",
            ShareRowExclusive => "ShareRowExclusiveLock",
            Exclusive => "ExclusiveLock",
            AccessExclusive => "AccessExclusiveLock",
        }
    }
}

/// LOCKTAG
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum LockTarget {
    Table(TreeId),
    /// CREATE INDEX on a table, one at a time; not shown
    NewIndex(TreeId),
    /// the two halves of the key; the last field is 1 for a bigint, 2 for
    /// two integers
    Advisory(u32, u32, u16),
}

#[derive(Debug, Clone)]
struct Held {
    pid: i32,
    mode: LockMode,
    /// it outlives the transaction
    session: bool,
    count: u32,
}

/// A lock as pg_locks shows it
#[derive(Debug, Clone)]
pub struct LockInfo {
    pub target: LockTarget,
    pub pid: i32,
    pub mode: LockMode,
    pub granted: bool,
}

/// Who is in the way; `ahead`: only because it has waited longer
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Blocker {
    pub pid: i32,
    pub ahead: bool,
}

#[derive(Debug, Default)]
pub(super) struct Locks {
    held: BTreeMap<LockTarget, Vec<Held>>,
    /// first come, first served
    waiting: BTreeMap<LockTarget, Vec<(i32, LockMode)>>,
}

impl Locks {
    /// LockAcquire() and ProcSleep(): what stops a session from having this
    /// lock. Those who hold a conflicting one, and those who wait for one
    /// and came first, unless they wait for this session too.
    pub fn blockers(&self, pid: i32, target: LockTarget, mode: LockMode) -> Vec<Blocker> {
        let bad = mode.conflicts();
        let mut out = Vec::new();
        let mut mine = 0u16;
        for h in self.held.get(&target).into_iter().flatten() {
            if h.pid == pid {
                mine |= h.mode.bit();
            } else if bad & h.mode.bit() != 0 && !out.iter().any(|b: &Blocker| b.pid == h.pid) {
                out.push(Blocker { pid: h.pid, ahead: false });
            }
        }
        // a lock at least as strong is there already
        if mine != 0 && self.held[&target].iter().any(|h| h.pid == pid && (h.mode == mode || h.mode.conflicts() & bad == bad && h.mode > mode)) {
            return vec![];
        }
        for (p, m) in self.waiting.get(&target).into_iter().flatten() {
            if *p == pid {
                break;
            }
            if bad & m.bit() != 0 && m.conflicts() & mine == 0 && !out.iter().any(|b| b.pid == *p) {
                out.push(Blocker { pid: *p, ahead: true });
            }
        }
        out
    }

    pub fn grant(&mut self, pid: i32, target: LockTarget, mode: LockMode, session: bool) {
        let l = self.held.entry(target).or_default();
        match l.iter_mut().find(|h| h.pid == pid && h.mode == mode && h.session == session) {
            Some(h) => h.count += 1,
            None => l.push(Held { pid, mode, session, count: 1 }),
        }
    }

    /// Give one back; false if the session does not have it
    pub fn release(&mut self, pid: i32, target: LockTarget, mode: LockMode, session: bool) -> bool {
        let Some(l) = self.held.get_mut(&target) else { return false };
        let Some(i) = l.iter().position(|h| h.pid == pid && h.mode == mode && h.session == session) else { return false };
        l[i].count -= 1;
        if l[i].count == 0 {
            l.remove(i);
            if l.is_empty() {
                self.held.remove(&target);
            }
        }
        true
    }

    /// All session-level locks of a session
    pub fn release_session(&mut self, pid: i32) {
        self.held.retain(|_, l| {
            l.retain(|h| h.pid != pid || !h.session);
            !l.is_empty()
        });
    }

    pub fn enter(&mut self, pid: i32, target: LockTarget, mode: LockMode) {
        let mine = self.held.get(&target).into_iter().flatten().filter(|h| h.pid == pid).map(|h| h.mode.bit()).fold(0, |a, b| a | b);
        let q = self.waiting.entry(target).or_default();
        if q.iter().any(|w| *w == (pid, mode)) {
            return;
        }
        q.retain(|w| w.0 != pid);
        // before those who wait for a lock this session has
        let at = q.iter().position(|w| w.1.conflicts() & mine != 0).unwrap_or(q.len());
        q.insert(at, (pid, mode));
    }

    pub fn leave(&mut self, pid: i32, target: LockTarget) {
        if let Some(q) = self.waiting.get_mut(&target) {
            q.retain(|w| w.0 != pid);
            if q.is_empty() {
                self.waiting.remove(&target);
            }
        }
    }

    /// DeadLockCheck()'s way out: `pid` goes in front of `other`
    pub fn overtake(&mut self, pid: i32, other: i32, target: LockTarget) {
        if let Some(q) = self.waiting.get_mut(&target)
            && let Some(i) = q.iter().position(|w| w.0 == pid)
            && let Some(j) = q.iter().position(|w| w.0 == other)
            && j < i
        {
            let w = q.remove(i);
            q.insert(j, w);
        }
    }

    pub fn list(&self) -> Vec<LockInfo> {
        let mut out = Vec::new();
        for (t, l) in self.held.iter().filter(|(t, _)| !matches!(t, LockTarget::NewIndex(_))) {
            for (i, h) in l.iter().enumerate() {
                // a lock held at both levels is one lock
                if !l[..i].iter().any(|o| o.pid == h.pid && o.mode == h.mode) {
                    out.push(LockInfo { target: *t, pid: h.pid, mode: h.mode, granted: true });
                }
            }
        }
        for (t, q) in &self.waiting {
            out.extend(q.iter().map(|(p, m)| LockInfo { target: *t, pid: *p, mode: *m, granted: false }));
        }
        out
    }
}
