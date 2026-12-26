//! LISTEN, NOTIFY and UNLISTEN (commands/async.c).
//!
//! What a transaction says is kept with it, and goes with what is undone.
//! When it commits, its messages go into one queue for all sessions, in the
//! order of the commits. The sessions that listen each have a position in
//! that queue and are told that there is something to read; they do so when
//! they are idle and in no transaction block.
//!
//! PostgreSQL's queue is in files, up to 8 GB of them (max_notify_queue_pages).
//! This one is in memory, with the same pages, and takes at most a quarter of
//! what the server may use.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::error::{PgError, PgResult, code};
use crate::pg_err;
use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// NAMEDATALEN, QUEUE_PAGESIZE, NOTIFY_PAYLOAD_MAX_LENGTH
const NAMEDATALEN: usize = 64;
const PAGE: usize = 8192;
const PAYLOAD_MAX: usize = PAGE - NAMEDATALEN - 128;
/// offsetof(AsyncQueueEntry, data): the length, the database, the
/// transaction and the sender's pid
const HEADER: usize = 16;
/// QUEUEALIGN(AsyncQueueEntryEmptySize)
const SMALLEST: usize = 20;
/// QUEUE_CLEANUP_DELAY: how many pages a session may be behind before it is
/// woken for messages that are not for it
const CLEANUP_DELAY: u64 = 4;
/// QUEUE_FULL_WARN_INTERVAL
const WARN_INTERVAL: Duration = Duration::from_secs(5);
/// how much a session reads at a time
const BATCH: usize = 1 << 18;

/// What a transaction has asked for, oldest first
#[derive(Debug, Clone)]
enum Item {
    Listen(String),
    Unlisten(String),
    UnlistenAll,
    Notify(Arc<(String, String)>),
}

/// pendingActions and pendingNotifies
#[derive(Debug, Default)]
pub struct Pending {
    items: Vec<Item>,
    /// the messages among them: the same one is sent once
    said: HashSet<Arc<(String, String)>>,
}

impl Pending {
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// AtSubAbort_Notify(): what came after the first `n` is undone
    pub fn truncate(&mut self, n: usize) {
        for i in self.items.drain(n.min(self.items.len())..) {
            if let Item::Notify(m) = i {
                self.said.remove(&m);
            }
        }
    }

    pub fn listen(&mut self, channel: &str) {
        self.items.push(Item::Listen(channel.into()));
    }

    /// None: all channels
    pub fn unlisten(&mut self, channel: Option<&str>) {
        self.items.push(channel.map_or(Item::UnlistenAll, |c| Item::Unlisten(c.into())));
    }

    /// Async_Notify()
    pub fn notify(&mut self, channel: &str, payload: &str) -> PgResult<()> {
        if channel.is_empty() {
            return pg_err!(code::INVALID_PARAMETER_VALUE, "channel name cannot be empty");
        }
        if channel.len() >= NAMEDATALEN {
            return pg_err!(code::INVALID_PARAMETER_VALUE, "channel name too long");
        }
        if payload.len() >= PAYLOAD_MAX {
            return pg_err!(code::INVALID_PARAMETER_VALUE, "payload string too long");
        }
        // (An earlier one of an outer subtransaction is only undone together
        // with this one)
        let m = Arc::new((channel.to_string(), payload.to_string()));
        if self.said.insert(m.clone()) {
            self.items.push(Item::Notify(m));
        }
        Ok(())
    }
}

/// A message for a client
#[derive(Debug, Clone, PartialEq)]
pub struct Notification {
    /// the session that sent it
    pub pid: i32,
    pub channel: String,
    pub payload: String,
}

/// QueuePosition
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
struct Pos {
    page: u64,
    offset: usize,
}

struct Listener {
    channels: BTreeSet<String>,
    pos: Pos,
}

#[derive(Default)]
struct State {
    /// the pages from the tail on
    pages: VecDeque<Vec<u8>>,
    /// the number of the first of them
    tail: u64,
    head: Pos,
    listeners: BTreeMap<i32, Listener>,
    /// how to wake the sessions
    wakers: BTreeMap<i32, Box<dyn Fn() + Send>>,
    warned: Option<Instant>,
    /// a warning for the session that filled the queue
    warning: Option<(i32, String)>,
}

/// AsyncQueueControl, and what is in the queue
#[derive(Default)]
pub struct Queue(Mutex<State>);

/// asyncQueueAdvance(): what comes after an entry
fn advance(p: Pos, len: usize) -> Pos {
    let offset = p.offset + len;
    if offset + SMALLEST > PAGE { Pos { page: p.page + 1, offset: 0 } } else { Pos { offset, ..p } }
}

fn entry_length(channel: &str, payload: &str) -> usize {
    (HEADER + channel.len() + payload.len() + 2).next_multiple_of(4)
}

/// Where the queue ends after an entry, and where that entry is: one that
/// does not fit on the page goes on the next
fn place(head: Pos, len: usize) -> (Pos, Pos) {
    let at = if head.offset + len > PAGE { Pos { page: head.page + 1, offset: 0 } } else { head };
    (at, advance(at, len))
}

/// max_notify_queue_pages, or what there is memory for
fn max_pages() -> u64 {
    let set = crate::guc::default("max_notify_queue_pages").and_then(|v| v.parse().ok()).unwrap_or(1 << 20);
    let room = (crate::memory::server_limit() / 4 / PAGE) as u64;
    set.min(room.max(64))
}

impl State {
    /// asyncQueueAdvanceTail()
    fn trim(&mut self) {
        let tail = self.listeners.values().map(|l| l.pos.page).min().unwrap_or(self.head.page);
        while self.tail < tail {
            self.pages.pop_front();
            self.tail += 1;
        }
    }

    /// asyncQueueUsage()
    fn usage(&self) -> f64 {
        (self.head.page - self.tail) as f64 / max_pages() as f64
    }

    /// asyncQueueFillWarning()
    fn warn(&mut self, pid: i32) {
        let full = self.usage();
        if full < 0.5 || self.warned.is_some_and(|t| t.elapsed() < WARN_INTERVAL) {
            return;
        }
        self.warned = Some(Instant::now());
        let mut m = format!("NOTIFY queue is {:.0}% full", full * 100.0);
        if let Some((pid, _)) = self.listeners.iter().min_by_key(|(_, l)| l.pos) {
            m += &format!("\u{1}The server process with PID {pid} is among those with the oldest transactions.\u{1}The NOTIFY queue cannot be emptied until that process ends its current transaction.\u{1}01000");
        }
        self.warning = Some((pid, m));
    }

    /// asyncQueueAddEntries(), for one
    fn add(&mut self, pid: i32, channel: &str, payload: &str) {
        let len = entry_length(channel, payload);
        let (at, next) = place(self.head, len);
        let i = (at.page - self.tail) as usize;
        while self.pages.len() <= i {
            self.pages.push_back(Vec::new());
        }
        let p = &mut self.pages[i];
        p.resize(at.offset, 0);
        p.extend((len as u32).to_le_bytes());
        p.extend([0; 8]);
        p.extend(pid.to_le_bytes());
        for s in [channel, payload] {
            p.extend_from_slice(s.as_bytes());
            p.push(0);
        }
        p.resize(at.offset + len, 0);
        self.head = next;
    }
}

/// What a transaction that is about to commit does to the queue
pub struct Commit<'a> {
    state: MutexGuard<'a, State>,
    pending: Pending,
}

impl Queue {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// PreCommit_Notify(): may the transaction commit? The queue is locked
    /// until it has
    pub fn commit(&self, pid: i32, pending: Pending) -> PgResult<Commit<'_>> {
        let mut state = self.lock();
        let (tail, max) = (state.tail, max_pages());
        let mut head = state.head;
        // (it is looked at when a page is begun)
        let mut page = None;
        for i in &pending.items {
            let Item::Notify(m) = i else { continue };
            if page != Some(head.page) {
                page = Some(head.page);
                if page.is_some_and(|p| p - tail >= max) {
                    return Err(PgError::new("54000", "too many notifications in the NOTIFY queue"));
                }
            }
            head = place(head, entry_length(&m.0, &m.1)).1;
        }
        if page.is_some() {
            state.warn(pid);
        }
        Ok(Commit { state, pending })
    }

    /// asyncQueueReadAllNotifications(): the next messages for a session. It
    /// has read them then; none: it has read all
    pub fn read(&self, pid: i32) -> Vec<Notification> {
        let mut g = self.lock();
        let s = &mut *g;
        let Some(l) = s.listeners.get_mut(&pid) else { return vec![] };
        let (mut out, mut size) = (Vec::new(), 0);
        let before = l.pos.page;
        while l.pos != s.head && size < BATCH {
            let p = &s.pages[(l.pos.page - s.tail) as usize];
            // (the rest of the page is empty: asyncQueueAddEntries()'s dummy)
            let Some(e) = p.get(l.pos.offset..).filter(|e| !e.is_empty()) else {
                l.pos = Pos { page: l.pos.page + 1, offset: 0 };
                continue;
            };
            let int = |i: usize| i32::from_le_bytes([e[i], e[i + 1], e[i + 2], e[i + 3]]);
            let len = int(0) as usize;
            let mut texts = e[HEADER..len].split(|b| *b == 0).map(|b| String::from_utf8_lossy(b).into_owned());
            let (channel, payload) = (texts.next().unwrap_or_default(), texts.next().unwrap_or_default());
            if l.channels.contains(&channel) {
                size += len;
                out.push(Notification { pid: int(12), channel, payload });
            }
            l.pos = advance(l.pos, len);
        }
        if l.pos.page != before {
            s.trim();
        }
        out
    }

    /// pg_listening_channels()
    pub fn channels(&self, pid: i32) -> Vec<String> {
        self.lock().listeners.get(&pid).map(|l| l.channels.iter().cloned().collect()).unwrap_or_default()
    }

    /// pg_notification_queue_usage()
    pub fn usage(&self) -> f64 {
        let mut s = self.lock();
        s.trim();
        s.usage()
    }

    /// How to tell a session that there is something to read
    pub fn on_message(&self, pid: i32, wake: impl Fn() + Send + 'static) {
        self.lock().wakers.insert(pid, Box::new(wake));
    }

    /// The warning of the transaction that the session has just committed
    pub fn take_warning(&self, pid: i32) -> Option<String> {
        let mut s = self.lock();
        if s.warning.as_ref()?.0 != pid {
            return None;
        }
        s.warning.take().map(|w| w.1)
    }

    /// Async_UnlistenAll(), at once
    pub fn unlisten_all(&self, pid: i32) {
        let mut s = self.lock();
        if s.listeners.remove(&pid).is_some() {
            s.trim();
        }
    }

    /// Async_UnlistenOnExit()
    pub fn leave(&self, pid: i32) {
        self.unlisten_all(pid);
        self.lock().wakers.remove(&pid);
    }
}

impl Commit<'_> {
    /// AtCommit_Notify(): the transaction has committed
    pub fn done(mut self, pid: i32) {
        let s = &mut *self.state;
        // A new listener gets what is sent from here on, by this transaction
        // too: older messages came from transactions whose changes it can see
        for i in &self.pending.items {
            match i {
                Item::Listen(c) => {
                    let pos = s.head;
                    s.listeners.entry(pid).or_insert_with(|| Listener { channels: BTreeSet::new(), pos }).channels.insert(c.clone());
                }
                Item::Unlisten(c) => {
                    if let Some(l) = s.listeners.get_mut(&pid) {
                        l.channels.remove(c);
                    }
                }
                Item::UnlistenAll => drop(s.listeners.remove(&pid)),
                Item::Notify(_) => {}
            }
        }
        if s.listeners.get(&pid).is_some_and(|l| l.channels.is_empty()) {
            s.listeners.remove(&pid);
        }
        let before = s.head;
        let mut channels = HashSet::new();
        for i in &self.pending.items {
            if let Item::Notify(m) = i {
                s.add(pid, &m.0, &m.1);
                channels.insert(m.0.as_str());
            }
        }
        // SignalBackends()
        if !channels.is_empty() {
            for (pid, l) in &mut s.listeners {
                let wake = if channels.iter().any(|c| l.channels.contains(*c)) {
                    true
                } else if l.pos >= before {
                    // none of these are for it
                    l.pos = s.head;
                    false
                } else {
                    s.head.page - l.pos.page >= CLEANUP_DELAY
                };
                if let (true, Some(f)) = (wake, s.wakers.get(pid)) {
                    f();
                }
            }
        }
        s.trim();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn say(q: &Queue, pid: i32, f: impl FnOnce(&mut Pending)) {
        let mut p = Pending::default();
        f(&mut p);
        q.commit(pid, p).unwrap().done(pid);
    }

    #[test]
    fn queue_order_and_pages() {
        let q = Queue::default();
        say(&q, 1, |p| p.notify("a", "before").unwrap());
        say(&q, 2, |p| p.listen("a"));
        say(&q, 3, |p| p.listen("b"));
        let texts: Vec<String> = (0..500).map(|i| format!("{i}{}", "x".repeat(i * 37 % 7000))).collect();
        for t in &texts {
            say(&q, 1, |p| p.notify("a", t).unwrap());
        }
        // the one that is not concerned does not hold the queue
        {
            let s = q.lock();
            assert_eq!(s.listeners[&3].pos, s.head);
        }
        assert!(q.usage() > 0.0);
        let mut got = Vec::new();
        loop {
            let more = q.read(2);
            if more.is_empty() {
                break;
            }
            got.extend(more.into_iter().map(|n| n.payload));
        }
        assert_eq!(got, texts);
        assert_eq!(q.usage(), 0.0);
        assert!(q.lock().pages.len() <= 1);
        say(&q, 2, |p| p.unlisten(None));
        say(&q, 1, |p| p.notify("a", "after").unwrap());
        assert!(q.read(2).is_empty());
    }

    #[test]
    fn pending_is_undone() {
        let mut p = Pending::default();
        p.notify("a", "1").unwrap();
        let mark = p.len();
        p.notify("a", "1").unwrap();
        p.notify("a", "2").unwrap();
        assert_eq!(p.len(), 2);
        p.truncate(mark);
        p.notify("a", "2").unwrap();
        assert_eq!(p.len(), 2);
        assert!(p.notify("", "").is_err() && p.notify(&"c".repeat(64), "").is_err() && p.notify("c", &"p".repeat(8000)).is_err());
        assert!(p.notify(&"c".repeat(63), &"p".repeat(7999)).is_ok());
    }
}
