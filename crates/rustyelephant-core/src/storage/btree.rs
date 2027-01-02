//! Index-organized B+-trees with dual pointers (OrioleDB src/btree/*).
//!
//! Every table is a tree keyed by its primary key; leaf tuples are the rows.
//! A downlink in an in-memory non-leaf page points either to another
//! in-memory page or to a storage block ("dual pointers"), so there is no
//! buffer mapping table: storage pages are loaded on demand and the
//! downlink is swapped to the in-memory page.
//!
//! A leaf whose changes are not in an image yet, because their transactions
//! still run or there was no checkpoint since, can leave the memory, too: it
//! goes to a temporary file as it is ([`Btrees::swap_out`]).
//!
//! On-disk page format (8 KB, little endian):
//!   0  magic u32 "OREL"   4 flags u16 (LEAF=4)   6 level u16
//!   8  nitems u16         10 reserved u16        12 checkpoint number u32
//!   16 items ...          8188 CRC-32C of bytes 0..8188
//! leaf item:  key row, data row         (versions on disk are always frozen)
//! inner page: child0 block u32, then (key row, child block u32) per separator
//!
//! Portions Copyright (c) 2021-2026, Oriole DB Inc.
//! Portions Copyright (c) 2025-2026, Supabase Inc.

use super::codec::{self, Key, Reader, cmp_keys};
use crate::catalog::Row;
use crate::error::{PgError, PgResult};
use crate::platform::FileExt;
use crate::gist::{self, Union};
use crate::spill::Scratch;
use std::cmp::Ordering;
use crate::fast::HashMap;
use std::collections::BTreeSet;
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};

pub const BLCKSZ: usize = 8192;
const PAGE_HEADER: usize = 16;
const PAGE_USABLE: usize = BLCKSZ - PAGE_HEADER - 4;
const MAGIC: u32 = 0x4C45_524F; // "OREL"
const FLAG_LEAF: u16 = 0x0004;
/// Largest tuple accepted: a page must hold at least two of them.
pub const MAX_TUPLE: usize = PAGE_USABLE / 2 - 32;

/// A page with less than this is merged with the one beside it, if the two do
/// not fill more than MERGED: that leaves room before it is split again
const SPARSE: usize = PAGE_USABLE / 5 * 2;
const MERGED: usize = PAGE_USABLE / 5 * 4;
/// The same for VACUUM FULL
const PACKED: usize = PAGE_USABLE / 10 * 9;

/// (Page::filled)
const UNKNOWN: usize = usize::MAX;

pub type PageId = usize;
pub type BlockNo = u32;
pub type TreeId = u32;
pub type Oxid = u64;
pub type UndoLoc = u64;

/// Downlink of a non-leaf page: the dual pointer.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Downlink {
    Mem(PageId),
    Disk(BlockNo),
    /// a leaf with changes, in the temporary file
    Swap(usize),
}

/// Leaf tuple header (BTreeLeafTuphdr): writer transaction, deleted flag,
/// and the location of the previous version in the undo log.
#[derive(Debug, Clone, PartialEq)]
pub struct TupleHdr {
    /// oxid of the transaction that wrote this version; 0 = frozen
    pub xact: Oxid,
    pub deleted: bool,
    /// previous version in the undo log; 0 = none
    pub undo: UndoLoc,
}

impl TupleHdr {
    pub fn frozen() -> Self {
        TupleHdr { xact: 0, deleted: false, undo: 0 }
    }
}

#[derive(Debug, Clone)]
pub struct LeafTuple {
    pub key: Key,
    pub hdr: TupleHdr,
    pub row: Row,
    /// space reserved for an older (possibly larger) version that a
    /// checkpoint image may still need; cleared when the tuple is frozen
    pub reserve: u32,
}

impl LeafTuple {
    pub fn new(key: Key, hdr: TupleHdr, row: Row) -> Self {
        LeafTuple { key, hdr, row, reserve: 0 }
    }
    pub fn data_size(&self) -> usize {
        codec::encoded_len(&self.key) + codec::encoded_len(&self.row)
    }
    fn size(&self) -> usize {
        self.data_size().max(self.reserve as usize) + 16
    }
    /// in a page
    fn taken(&self) -> usize {
        self.size() - 16 + 4
    }
}

#[derive(Debug)]
pub enum Body {
    Leaf(Vec<LeafTuple>),
    /// children.len() == keys.len() + 1; child i holds keys in [keys[i-1], keys[i])
    Inner { level: u16, keys: Vec<Key>, children: Vec<Downlink> },
}

#[derive(Debug)]
pub struct Page {
    pub body: Body,
    /// block holding this page's image in the latest checkpoint
    pub block: Option<BlockNo>,
    /// modified since that image was written
    pub dirty: bool,
    /// the transactions that were running then and have changed it: once one
    /// of them has ended, the image is not right any more
    pub pending: Vec<Oxid>,
    /// somebody has used it since sweep() came by
    hot: AtomicBool,
    /// what size() found, until something may change
    filled: AtomicUsize,
}

impl Page {
    fn new(body: Body, block: Option<BlockNo>) -> Page {
        Page { body, block, dirty: block.is_none(), pending: vec![], hot: AtomicBool::new(true), filled: AtomicUsize::new(UNKNOWN) }
    }
    fn touch(&self) {
        if !self.hot.load(Relaxed) {
            self.hot.store(true, Relaxed);
        }
    }
    fn size(&self) -> usize {
        let n = self.filled.load(Relaxed);
        if n != UNKNOWN {
            return n;
        }
        let n = self.count();
        self.filled.store(n, Relaxed);
        n
    }
    fn count(&self) -> usize {
        match &self.body {
            Body::Leaf(items) => items.iter().map(LeafTuple::taken).sum(),
            Body::Inner { keys, children, .. } => 4 * children.len() + keys.iter().map(|k| codec::encoded_len(k)).sum::<usize>(),
        }
    }
}

/// Storage file of one tree plus its copy-on-write free-space state.
#[derive(Debug, Default)]
pub struct TreeFile {
    pub path: Option<PathBuf>,
    pub file: Option<Arc<File>>,
    /// the root in the latest checkpoint image
    pub root: Option<BlockNo>,
    /// file length in blocks, as recorded by the latest checkpoint map
    pub nblocks: u32,
    /// blocks referenced by the latest checkpoint image
    pub used: BTreeSet<BlockNo>,
    /// blocks that the next image does not need any more: those of pages that
    /// were merged, and those that the running checkpoint replaced
    pub released: Vec<BlockNo>,
    /// blocks written by the running checkpoint, and by those before it that
    /// failed: pages refer to them already
    pub allocated: BTreeSet<BlockNo>,
    /// free blocks usable by the running checkpoint
    pub free: Vec<BlockNo>,
}

impl TreeFile {
    /// The next image does not need this block. One that no image on disk
    /// has can be used again at once
    pub fn release(&mut self, b: BlockNo) {
        if self.allocated.remove(&b) {
            self.free.push(b);
        } else {
            self.released.push(b);
        }
    }
}

#[derive(Debug)]
pub struct Tree {
    pub id: TreeId,
    pub root: Downlink,
    pub file: TreeFile,
}

/// A leaf in the temporary file, and what is known of it without reading it
#[derive(Debug)]
struct Swapped {
    at: u64,
    len: u32,
    block: Option<BlockNo>,
    dirty: bool,
    pending: Vec<Oxid>,
}

/// The temporary file of leaves, in pieces of SWAP_UNIT << class bytes
#[derive(Debug, Default)]
struct SwapFile {
    file: Option<Scratch>,
    end: u64,
    slots: Vec<Option<Swapped>>,
    free_slots: Vec<usize>,
    /// by class
    free: Vec<Vec<u64>>,
}

const SWAP_UNIT: usize = 4096;

impl SwapFile {
    fn class(len: usize) -> usize {
        len.div_ceil(SWAP_UNIT).next_power_of_two().trailing_zeros() as usize
    }

    fn put(&mut self, data: &[u8], block: Option<BlockNo>, dirty: bool, pending: Vec<Oxid>) -> PgResult<usize> {
        if self.file.is_none() {
            self.file = Some(Scratch::create()?);
        }
        let class = Self::class(data.len());
        if self.free.len() <= class {
            self.free.resize(class + 1, vec![]);
        }
        let at = self.free[class].last().copied().unwrap_or(self.end);
        self.file.as_ref().expect("just made").write_at(data, at)?;
        if self.free[class].pop().is_none() {
            self.end += (SWAP_UNIT << class) as u64;
        }
        let s = Some(Swapped { at, len: data.len() as u32, block, dirty, pending });
        Ok(match self.free_slots.pop() {
            Some(i) => {
                self.slots[i] = s;
                i
            }
            None => {
                self.slots.push(s);
                self.slots.len() - 1
            }
        })
    }

    fn read(&self, slot: usize) -> PgResult<Vec<u8>> {
        let s = self.slots[slot].as_ref().expect("a leaf is there");
        let mut b = vec![0; s.len as usize];
        self.file.as_ref().expect("a leaf is there").read_at(&mut b, s.at)?;
        Ok(b)
    }

    fn take(&mut self, slot: usize) -> Swapped {
        let s = self.slots[slot].take().expect("a leaf is there");
        self.free[Self::class(s.len as usize)].push(s.at);
        self.free_slots.push(slot);
        if self.free_slots.len() == self.slots.len() {
            // (nothing is left: its space goes back)
            *self = SwapFile::default();
        }
        s
    }
}

/// Result of looking a key up in a leaf.
pub struct Located {
    /// the pages above it, and which child of each
    path: Vec<(PageId, usize)>,
    pub leaf: PageId,
    pub pos: Result<usize, usize>,
}

#[derive(Default)]
pub struct Btrees {
    pages: Vec<Option<Page>>,
    free_pages: Vec<PageId>,
    pub trees: HashMap<TreeId, Tree>,
    pub dir: Option<PathBuf>,
    /// what is below each child of an inner page of a GiST index
    unions: HashMap<PageId, Vec<Option<Vec<Union>>>>,
    swap: SwapFile,
    /// where sweep() goes on
    hand: usize,
    /// pages loaded from storage (statistics)
    pub loads: u64,
    /// the page to split got its last tuple: only that goes to a new page
    append: Option<f64>,
}

fn io_err(e: std::io::Error) -> PgError {
    PgError::new("58030", format!("could not access storage: {e}"))
}

fn corrupt(what: &str) -> PgError {
    PgError::new("XX001", format!("invalid page in block: {what}"))
}

/// The SQLSTATE of what a reader is told that shares the trees with others:
/// a page is not in memory, and only who has them alone can load it
const ABSENT: &str = "absent";

fn absent() -> PgError {
    PgError::new(ABSENT, "page is not in memory")
}

pub fn is_absent(e: &PgError) -> bool {
    e.sqlstate == ABSENT
}

/// The ways through a tree, for those who have it alone and load the pages
/// that they need, and for those who read it with others ([`Shared`])
pub trait Walk {
    fn here(&self) -> &Btrees;

    /// Resolve the root downlink to an in-memory page.
    fn root_page(&mut self, tree: TreeId) -> PgResult<PageId>;

    /// Resolve child `idx` of an inner page
    fn child(&mut self, tree: TreeId, parent: PageId, idx: usize) -> PgResult<PageId>;

    /// The union of what is below a child, in each column (gistunion())
    fn union_of(&mut self, tree: TreeId, pid: PageId, idx: usize) -> PgResult<&[Union]>;

    /// Where a piece of so many leaf pages ends that starts where the range
    /// does, or that ends there (`back`): at the first key of what follows,
    /// or the first key of the piece. None: there is not more than that
    fn piece(&mut self, tree: TreeId, range: &codec::KeyRange, back: bool, leaves: usize) -> PgResult<Option<Key>> {
        let mut pid = self.root_page(tree)?;
        let mut edge = None;
        loop {
            let (idx, next) = match &self.here().page(pid).body {
                Body::Leaf(_) => return Ok(edge),
                Body::Inner { level, keys, children } => {
                    let idx = match if back { &range.hi } else { &range.lo } {
                        None if back => keys.len(),
                        None => 0,
                        Some((b, true)) if back => keys.partition_point(|k| codec::cmp_prefix(k, b) != Ordering::Greater),
                        Some((b, false)) if back => keys.partition_point(|k| codec::cmp_prefix(k, b) == Ordering::Less),
                        // (what has the same beginning may be before that key)
                        Some((b, true)) if keys.first().is_some_and(|k| b.len() < k.len()) => keys.partition_point(|k| codec::cmp_prefix(k, b) == Ordering::Less),
                        Some((b, _)) => keys.partition_point(|k| codec::cmp_prefix(k, b) != Ordering::Greater),
                    };
                    if *level == 1 {
                        let there = if back { idx.checked_sub(leaves).map(|i| &keys[i]) } else { keys.get(idx + leaves - 1) };
                        return Ok(there.cloned().or(edge));
                    }
                    debug_assert!(idx < children.len());
                    let side = if back { idx.checked_sub(1).map(|i| &keys[i]) } else { keys.get(idx) };
                    (idx, side.cloned())
                }
            };
            edge = next.or(edge);
            pid = self.child(tree, pid, idx)?;
        }
    }

    /// Descend to the leaf that holds `key`; returns the path of (inner page, child index).
    fn descend(&mut self, tree: TreeId, key: &[crate::types::Datum]) -> PgResult<(Vec<(PageId, usize)>, PageId)> {
        let mut path = Vec::new();
        let mut pid = self.root_page(tree)?;
        loop {
            let idx = match &self.here().page(pid).body {
                Body::Leaf(_) => return Ok((path, pid)),
                Body::Inner { keys, .. } => keys.partition_point(|k| cmp_keys(k, key) != Ordering::Greater),
            };
            path.push((pid, idx));
            pid = self.child(tree, pid, idx)?;
        }
    }

    fn locate(&mut self, tree: TreeId, key: &[crate::types::Datum]) -> PgResult<Located> {
        let (path, leaf) = self.descend(tree, key)?;
        let pos = match &self.here().page(leaf).body {
            Body::Leaf(items) => items.binary_search_by(|t| cmp_keys(&t.key, key)),
            _ => unreachable!(),
        };
        Ok(Located { path, leaf, pos })
    }

    /// The leaf tuples of a range in reverse key order, until `f` returns
    /// false. `values`: without those whose first column is NULL
    fn for_each_back(&mut self, tree: TreeId, range: &codec::KeyRange, values: bool, f: &mut dyn FnMut(&LeafTuple) -> bool) -> PgResult<()> {
        let root = self.root_page(tree)?;
        self.visit_back(tree, root, range, values, f).map(|_| ())
    }

    fn visit_back(&mut self, tree: TreeId, pid: PageId, range: &codec::KeyRange, values: bool, f: &mut dyn FnMut(&LeafTuple) -> bool) -> PgResult<bool> {
        crate::interrupt::check_for_interrupts_locked()?;
        let null = |k: &Key| values && k.first().is_some_and(|d| d.is_null());
        let wanted: Vec<usize> = match &self.here().page(pid).body {
            Body::Leaf(items) => {
                let end = match &range.hi {
                    Some((b, _)) => items.partition_point(|t| codec::cmp_prefix(&t.key, b) != Ordering::Greater),
                    None => items.len(),
                };
                for t in items[..end].iter().rev().filter(|t| !null(&t.key)) {
                    if let Some((b, _)) = &range.lo
                        && codec::cmp_prefix(&t.key, b) == Ordering::Less
                    {
                        break;
                    }
                    if range.contains(&t.key) && !f(t) {
                        return Ok(false);
                    }
                }
                return Ok(true);
            }
            Body::Inner { keys, children, .. } => (0..children.len())
                .filter(|&i| i == 0 || !null(&keys[i - 1]))
                .filter(|&i| range.may_overlap(if i == 0 { None } else { Some(&keys[i - 1]) }, keys.get(i)))
                .collect(),
        };
        for i in wanted.into_iter().rev() {
            if !range.search.is_empty() && !gist::may_match(self.union_of(tree, pid, i)?, &range.search) {
                continue;
            }
            let c = self.child(tree, pid, i)?;
            if !self.visit_back(tree, c, range, values, f)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// How many leaves there are up to the one of a key, and altogether
    fn leaves(&mut self, tree: TreeId, key: Option<&[crate::types::Datum]>) -> PgResult<(usize, usize)> {
        let root = self.root_page(tree)?;
        self.count_leaves(tree, root, key)
    }

    fn count_leaves(&mut self, tree: TreeId, pid: PageId, key: Option<&[crate::types::Datum]>) -> PgResult<(usize, usize)> {
        let (level, n, at) = match &self.here().page(pid).body {
            Body::Leaf(_) => return Ok((1, 1)),
            Body::Inner { level, keys, children } => (*level, children.len(), key.map_or(children.len(), |key| keys.partition_point(|k| cmp_keys(k, key) != Ordering::Greater))),
        };
        if level <= 1 {
            return Ok(((at + 1).min(n), n));
        }
        let (mut before, mut all) = (0, 0);
        for i in 0..n {
            let c = self.child(tree, pid, i)?;
            let (b, a) = self.count_leaves(tree, c, if i == at { key } else { None })?;
            before += if i < at { a } else if i == at { b } else { 0 };
            all += a;
        }
        Ok((before, all))
    }

    fn get(&mut self, tree: TreeId, key: &[crate::types::Datum]) -> PgResult<Option<LeafTuple>> {
        let l = self.locate(tree, key)?;
        Ok(l.pos.ok().map(|i| self.here().tuple(l.leaf, i).clone()))
    }

    /// Visit every leaf tuple in key order (loading pages as needed).
    fn for_each(&mut self, tree: TreeId, f: &mut dyn FnMut(&LeafTuple)) -> PgResult<()> {
        let root = self.root_page(tree)?;
        self.visit(tree, root, f)
    }

    /// Visit the leaf tuples whose keys fall in `range`, pruning subtrees
    /// by their separator keys (only pages that can match are loaded).
    fn for_each_range(&mut self, tree: TreeId, range: &codec::KeyRange, f: &mut dyn FnMut(&LeafTuple)) -> PgResult<()> {
        self.for_each_range_while(tree, range, &mut |t| {
            f(t);
            true
        })
    }

    /// The same, until `f` returns false.
    fn for_each_range_while(&mut self, tree: TreeId, range: &codec::KeyRange, f: &mut dyn FnMut(&LeafTuple) -> bool) -> PgResult<()> {
        let root = self.root_page(tree)?;
        self.visit_range(tree, root, range, f).map(|_| ())
    }

    fn visit_range(&mut self, tree: TreeId, pid: PageId, range: &codec::KeyRange, f: &mut dyn FnMut(&LeafTuple) -> bool) -> PgResult<bool> {
        crate::interrupt::check_for_interrupts_locked()?;
        let wanted: Vec<usize> = match &self.here().page(pid).body {
            Body::Leaf(items) => {
                // binary search to the first candidate, stop past the upper bound
                let start = match &range.lo {
                    Some((b, _)) => items.partition_point(|t| codec::cmp_prefix(&t.key, b) == Ordering::Less),
                    None => 0,
                };
                for t in &items[start..] {
                    if let Some((b, _)) = &range.hi {
                        if codec::cmp_prefix(&t.key, b) == Ordering::Greater {
                            break;
                        }
                    }
                    if range.contains(&t.key) && !f(t) {
                        return Ok(false);
                    }
                }
                return Ok(true);
            }
            Body::Inner { keys, children, .. } => (0..children.len())
                .filter(|&i| range.may_overlap(if i == 0 { None } else { Some(&keys[i - 1]) }, keys.get(i)))
                .collect(),
        };
        for i in wanted {
            if !range.search.is_empty() && !gist::may_match(self.union_of(tree, pid, i)?, &range.search) {
                continue;
            }
            let c = self.child(tree, pid, i)?;
            if !self.visit_range(tree, c, range, f)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// The entries that match in the order of their distances
    /// (getNextNearest()): of all pages and entries that are known, the
    /// nearest one is next. Entries of the same distance are in the order of
    /// the tree, which makes it possible to go on after one of them
    fn for_each_near(&mut self, tree: TreeId, range: &codec::KeyRange, f: &mut dyn FnMut(&LeafTuple) -> bool) -> PgResult<()> {
        struct Near {
            ranks: Vec<gist::Rank>,
            /// of an entry: its place on the page, and its key
            entry: Option<(usize, Key)>,
            page: PageId,
        }
        impl Ord for Near {
            // (the heap has the greatest one first)
            fn cmp(&self, o: &Near) -> Ordering {
                gist::cmp_ranks(&o.ranks, &self.ranks).then_with(|| match (&self.entry, &o.entry) {
                    (None, None) => Ordering::Equal,
                    (None, _) => Ordering::Greater,
                    (_, None) => Ordering::Less,
                    (Some(a), Some(b)) => cmp_keys(&b.1, &a.1),
                })
            }
        }
        impl PartialOrd for Near {
            fn partial_cmp(&self, o: &Near) -> Option<Ordering> {
                Some(self.cmp(o))
            }
        }
        impl PartialEq for Near {
            fn eq(&self, o: &Near) -> bool {
                self.cmp(o).is_eq()
            }
        }
        impl Eq for Near {}

        let mut heap = std::collections::BinaryHeap::new();
        heap.push(Near { ranks: vec![], entry: None, page: self.root_page(tree)? });
        while let Some(next) = heap.pop() {
            crate::interrupt::check_for_interrupts_locked()?;
            let pid = next.page;
            if let Some((i, _)) = next.entry {
                if !f(self.here().tuple(pid, i)) {
                    return Ok(());
                }
                continue;
            }
            let n = match &self.here().page(pid).body {
                Body::Leaf(items) => {
                    for (i, t) in items.iter().enumerate().filter(|(_, t)| range.contains(&t.key)) {
                        let ranks = gist::ranks(&t.key, &range.search);
                        let seen = range.after.as_ref().is_some_and(|(r, k)| gist::cmp_ranks(&ranks, r).then_with(|| cmp_keys(&t.key, k)).is_le());
                        if !seen {
                            heap.push(Near { ranks, entry: Some((i, t.key.clone())), page: pid });
                        }
                    }
                    0
                }
                Body::Inner { children, .. } => children.len(),
            };
            for i in 0..n {
                let u = self.union_of(tree, pid, i)?;
                if !gist::may_match(u, &range.search) {
                    continue;
                }
                let ranks = gist::page_ranks(u, &range.search);
                let page = self.child(tree, pid, i)?;
                heap.push(Near { ranks, entry: None, page });
            }
        }
        Ok(())
    }

    fn visit(&mut self, tree: TreeId, pid: PageId, f: &mut dyn FnMut(&LeafTuple)) -> PgResult<()> {
        crate::interrupt::check_for_interrupts_locked()?;
        let n = match &self.here().page(pid).body {
            Body::Leaf(items) => {
                items.iter().for_each(|t| f(t));
                return Ok(());
            }
            Body::Inner { children, .. } => children.len(),
        };
        for i in 0..n {
            let c = self.child(tree, pid, i)?;
            self.visit(tree, c, f)?;
        }
        Ok(())
    }
}

/// Trees that several read at the same time: nothing in them changes
pub struct Shared<'a>(pub &'a Btrees);

impl Walk for Shared<'_> {
    fn here(&self) -> &Btrees {
        self.0
    }

    fn root_page(&mut self, tree: TreeId) -> PgResult<PageId> {
        match self.0.trees[&tree].root {
            Downlink::Mem(p) => Ok(p),
            _ => Err(absent()),
        }
    }

    fn child(&mut self, _tree: TreeId, parent: PageId, idx: usize) -> PgResult<PageId> {
        match &self.0.page(parent).body {
            Body::Inner { children, .. } => match children[idx] {
                Downlink::Mem(p) => {
                    self.0.page(p).touch();
                    Ok(p)
                }
                _ => Err(absent()),
            },
            Body::Leaf(_) => unreachable!(),
        }
    }

    fn union_of(&mut self, _tree: TreeId, pid: PageId, idx: usize) -> PgResult<&[Union]> {
        self.0.unions.get(&pid).and_then(|v| v[idx].as_deref()).ok_or_else(absent)
    }
}

impl Walk for Btrees {
    fn here(&self) -> &Btrees {
        self
    }

    /// Resolve the root downlink to an in-memory page.
    fn root_page(&mut self, tree: TreeId) -> PgResult<PageId> {
        match self.trees[&tree].root {
            Downlink::Mem(p) => Ok(p),
            dl => {
                let p = self.load(tree, dl)?;
                self.trees.get_mut(&tree).unwrap().root = Downlink::Mem(p);
                Ok(p)
            }
        }
    }

    /// Resolve child `idx` of an inner page, loading it from storage if needed.
    fn child(&mut self, tree: TreeId, parent: PageId, idx: usize) -> PgResult<PageId> {
        let dl = match &self.page(parent).body {
            Body::Inner { children, .. } => children[idx],
            Body::Leaf(_) => unreachable!(),
        };
        match dl {
            Downlink::Mem(p) => {
                self.page(p).touch();
                Ok(p)
            }
            dl => {
                let p = self.load(tree, dl)?;
                if let Body::Inner { children, .. } = &mut self.page_mut(parent).body {
                    children[idx] = Downlink::Mem(p);
                }
                Ok(p)
            }
        }
    }

    /// The union of what is below a child, in each column (gistunion())
    fn union_of(&mut self, tree: TreeId, pid: PageId, idx: usize) -> PgResult<&[Union]> {
        if self.unions.get(&pid).is_none_or(|v| v[idx].is_none()) {
            let c = self.child(tree, pid, idx)?;
            let mut all = Vec::new();
            let n = match &self.page(c).body {
                Body::Leaf(items) => {
                    items.iter().for_each(|t| gist::add_key(&mut all, &t.key));
                    0
                }
                Body::Inner { children, .. } => children.len(),
            };
            for i in 0..n {
                gist::join(&mut all, self.union_of(tree, c, i)?);
            }
            let Body::Inner { children, .. } = &self.page(pid).body else { unreachable!() };
            let n = children.len();
            self.unions.entry(pid).or_insert_with(|| vec![None; n])[idx] = Some(all);
        }
        Ok(self.unions[&pid][idx].as_deref().unwrap_or(&[]))
    }
}

/// _bt_findsplitloc(): a place near `at` to split a page of `n` items, where
/// both parts fit. `size`: of the items from one to another. (An item takes
/// less than half of a page, and the page was not full before the last one
/// came or grew, so there is such a place)
fn fitting(mut at: usize, n: usize, size: impl Fn(usize, usize) -> usize) -> usize {
    while at > 1 && size(0, at) > PAGE_USABLE {
        at -= 1;
    }
    while at + 1 < n && size(at, n) > PAGE_USABLE {
        at += 1;
    }
    at
}

impl Btrees {
    pub fn new(dir: Option<PathBuf>) -> Self {
        Btrees { dir, ..Default::default() }
    }

    pub fn page_count(&self) -> usize {
        self.pages.len() - self.free_pages.len()
    }

    pub fn alloc_page(&mut self, p: Page) -> PageId {
        if let Some(id) = self.free_pages.pop() {
            self.pages[id] = Some(p);
            id
        } else {
            self.pages.push(Some(p));
            self.pages.len() - 1
        }
    }

    pub fn free_page(&mut self, id: PageId) {
        self.unions.remove(&id);
        self.pages[id] = None;
        self.free_pages.push(id);
    }

    pub fn page(&self, id: PageId) -> &Page {
        self.pages[id].as_ref().expect("page in pool")
    }

    pub fn page_mut(&mut self, id: PageId) -> &mut Page {
        let p = self.pages[id].as_mut().expect("page in pool");
        *p.filled.get_mut() = UNKNOWN;
        p
    }

    pub fn tree_path(dir: &Path, id: TreeId) -> PathBuf {
        dir.join("trees").join(format!("{id}.data"))
    }

    /// Create an empty tree (a single empty leaf in memory).
    pub fn create_tree(&mut self, id: TreeId) -> PgResult<()> {
        let root = self.alloc_page(Page::new(Body::Leaf(vec![]), None));
        let mut file = TreeFile::default();
        if let Some(dir) = &self.dir {
            super::space::beside(dir, id);
            let path = Self::tree_path(dir, id);
            let f = OpenOptions::new().read(true).write(true).create(true).truncate(true).open(&path).map_err(io_err)?;
            file.path = Some(path);
            file.file = Some(Arc::new(f));
        }
        self.trees.insert(id, Tree { id, root: Downlink::Mem(root), file });
        Ok(())
    }

    /// Open a tree whose image is in storage (used by recovery).
    pub fn open_tree(&mut self, id: TreeId, root: Option<BlockNo>, nblocks: u32, used: BTreeSet<BlockNo>) -> PgResult<()> {
        let dir = self.dir.clone().expect("open_tree needs a data directory");
        let path = Self::tree_path(&dir, id);
        let f = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&path).map_err(io_err)?;
        // (what a checkpoint wrote that did not get to its end, or what one
        // did not get to cut off)
        let size = nblocks as u64 * BLCKSZ as u64;
        if f.metadata().map_err(io_err)?.len() > size {
            f.set_len(size).map_err(io_err)?;
        }
        let image = root;
        let root = match root {
            Some(b) => Downlink::Disk(b),
            None => Downlink::Mem(self.alloc_page(Page::new(Body::Leaf(vec![]), None))),
        };
        let free = (0..nblocks).filter(|b| !used.contains(b)).rev().collect();
        let file = TreeFile { path: Some(path), file: Some(Arc::new(f)), root: image, nblocks, used, free, ..Default::default() };
        self.trees.insert(id, Tree { id, root, file });
        Ok(())
    }

    /// Remove a tree from memory; returns its file path (deleted by the caller).
    pub fn drop_tree(&mut self, id: TreeId) -> Option<PathBuf> {
        let tree = self.trees.remove(&id)?;
        let mut stack = vec![tree.root];
        while let Some(dl) = stack.pop() {
            if let Downlink::Swap(s) = dl {
                self.swap.take(s);
            }
            if let Downlink::Mem(pid) = dl {
                if let Body::Inner { children, .. } = &self.page(pid).body {
                    stack.extend(children.iter().copied());
                }
                self.free_page(pid);
            }
        }
        tree.file.path
    }

    pub fn has_tree(&self, id: TreeId) -> bool {
        self.trees.contains_key(&id)
    }

    // ------------------------------------------------------------------
    // Page I/O
    // ------------------------------------------------------------------

    fn load(&mut self, tree: TreeId, from: Downlink) -> PgResult<PageId> {
        crate::memory::not_mine(0, || self.load_page(tree, from))
    }

    fn load_page(&mut self, tree: TreeId, from: Downlink) -> PgResult<PageId> {
        let block = match from {
            Downlink::Mem(p) => return Ok(p),
            Downlink::Disk(b) => b,
            Downlink::Swap(s) => {
                let items = swapped_leaf(&self.swap.read(s)?).ok_or_else(|| corrupt("a leaf in a temporary file"))?;
                let s = self.swap.take(s);
                return Ok(self.alloc_page(Page { dirty: s.dirty, pending: s.pending, ..Page::new(Body::Leaf(items), s.block) }));
            }
        };
        let t = self.trees.get(&tree).expect("tree");
        let f = t.file.file.as_ref().ok_or_else(|| corrupt("tree has no storage file"))?;
        let mut buf = vec![0u8; BLCKSZ];
        f.read_exact_at(&mut buf, block as u64 * BLCKSZ as u64).map_err(io_err)?;
        let body = deserialize_page(&buf).ok_or_else(|| corrupt(&format!("tree {tree} block {block}")))?;
        self.loads += 1;
        Ok(self.alloc_page(Page::new(body, Some(block))))
    }

    pub fn write_block(&mut self, tree: TreeId, block: BlockNo, data: &[u8]) -> PgResult<()> {
        let t = self.trees.get(&tree).expect("tree");
        let f = t.file.file.as_ref().ok_or_else(|| corrupt("tree has no storage file"))?;
        f.write_all_at(data, block as u64 * BLCKSZ as u64).map_err(io_err)
    }

    pub fn tuple(&self, leaf: PageId, i: usize) -> &LeafTuple {
        match &self.page(leaf).body {
            Body::Leaf(items) => &items[i],
            _ => unreachable!(),
        }
    }

    /// Put another version in the place of a tuple
    pub fn replace(&mut self, leaf: PageId, i: usize, t: LeafTuple) {
        let filled = self.page(leaf).size() + t.taken() - self.tuple(leaf, i).taken();
        let p = self.page_mut(leaf);
        p.dirty = true;
        match &mut p.body {
            Body::Leaf(items) => items[i] = t,
            _ => unreachable!(),
        }
        *p.filled.get_mut() = filled;
    }

    /// Is there too much in a page?
    pub fn overfull(&self, leaf: PageId) -> bool {
        self.page(leaf).size() > PAGE_USABLE
    }

    // ------------------------------------------------------------------
    // Modification
    // ------------------------------------------------------------------

    /// Insert a tuple whose key is not present. `is_dead` tells page
    /// compaction which tuples may be removed before splitting.
    pub fn insert(&mut self, tree: TreeId, t: LeafTuple, is_dead: &dyn Fn(&LeafTuple) -> bool) -> PgResult<()> {
        let at = self.locate(tree, &t.key)?;
        self.insert_at(tree, at, t, is_dead)
    }

    /// The same where locate() has found that there is no such key
    pub fn insert_at(&mut self, tree: TreeId, at: Located, t: LeafTuple, is_dead: &dyn Fn(&LeafTuple) -> bool) -> PgResult<()> {
        Self::check_tuple_size(&t)?;
        let Located { path, leaf, pos } = at;
        let pos = pos.expect_err("a new key");
        // gistinserttuple(): the predicates above cover it
        if !self.unions.is_empty() {
            for (pid, idx) in &path {
                if let Some(u) = self.unions.get_mut(pid).and_then(|v| v.get_mut(*idx)?.as_mut()) {
                    gist::add_key(u, &t.key);
                }
            }
        }
        let filled = self.page(leaf).size() + t.taken();
        {
            let p = self.page_mut(leaf);
            p.dirty = true;
            let Body::Leaf(items) = &mut p.body else { unreachable!() };
            let last = pos == items.len();
            items.insert(pos, t);
            *p.filled.get_mut() = filled;
            self.append = if !last {
                None
            } else if tree & super::toast::TOAST != 0 {
                // chunks of large values come one after the other
                Some(1.0)
            } else {
                // _bt_findsplitloc(): so do ascending keys
                let end = path.iter().all(|(p, i)| matches!(&self.page(*p).body, Body::Inner { keys, .. } if *i == keys.len()));
                end.then_some(0.9)
            };
        }
        if self.page(leaf).size() <= PAGE_USABLE {
            return Ok(());
        }
        // compaction first (OrioleDB compacts a page before splitting it)
        {
            let p = self.page_mut(leaf);
            let Body::Leaf(items) = &mut p.body else { unreachable!() };
            items.retain(|x| !is_dead(x));
        }
        if self.page(leaf).size() <= PAGE_USABLE {
            return Ok(());
        }
        self.split(tree, path, leaf)
    }

    /// Re-check page fill after a tuple grew in place; compacts or splits.
    pub fn refit(&mut self, tree: TreeId, key: &[crate::types::Datum], is_dead: &dyn Fn(&LeafTuple) -> bool) -> PgResult<()> {
        self.append = None;
        let (path, leaf) = self.descend(tree, key)?;
        if self.page(leaf).size() <= PAGE_USABLE {
            return Ok(());
        }
        {
            let p = self.page_mut(leaf);
            let Body::Leaf(items) = &mut p.body else { unreachable!() };
            items.retain(|x| !is_dead(x) || cmp_keys(&x.key, key) == Ordering::Equal);
        }
        if self.page(leaf).size() <= PAGE_USABLE {
            return Ok(());
        }
        self.split(tree, path, leaf)
    }

    pub fn check_tuple_size(t: &LeafTuple) -> PgResult<()> {
        if t.size() > MAX_TUPLE {
            return Err(PgError::new("54000", format!("row is too big: size {}, maximum size {}", t.data_size(), MAX_TUPLE)));
        }
        Ok(())
    }

    /// Physically remove a tuple (rollback of an insert, replay, compaction).
    pub fn remove(&mut self, tree: TreeId, key: &[crate::types::Datum]) -> PgResult<bool> {
        let l = self.locate(tree, key)?;
        if let Ok(i) = l.pos {
            let filled = self.page(l.leaf).size() - self.tuple(l.leaf, i).taken();
            let p = self.page_mut(l.leaf);
            p.dirty = true;
            if let Body::Leaf(items) = &mut p.body {
                items.remove(i);
            }
            *p.filled.get_mut() = filled;
            return Ok(true);
        }
        Ok(false)
    }

    /// The leaf of a key, with the way to it, unless it is as its block has
    /// it
    pub fn changed_leaf(&mut self, tree: TreeId, key: &[crate::types::Datum]) -> Option<(Vec<(PageId, usize)>, PageId)> {
        let mut path = Vec::new();
        let mut dl = self.trees.get(&tree)?.root;
        loop {
            let pid = match (dl, path.last()) {
                (Downlink::Mem(p), _) => p,
                (Downlink::Swap(_), Some(&(parent, idx))) => self.child(tree, parent, idx).ok()?,
                (Downlink::Swap(_), None) => self.root_page(tree).ok()?,
                (Downlink::Disk(_), _) => return None,
            };
            let Body::Inner { keys, children, .. } = &self.page(pid).body else { return Some((path, pid)) };
            let idx = keys.partition_point(|k| cmp_keys(k, key) != Ordering::Greater);
            dl = children[idx];
            path.push((pid, idx));
        }
    }

    // ------------------------------------------------------------------
    // Making room
    // ------------------------------------------------------------------

    /// The block that a leaf in the temporary file has, if the next image
    /// can have the same. `runs`: does a transaction still run?
    pub fn swapped_block(&self, slot: usize, runs: &dyn Fn(Oxid) -> bool) -> Option<BlockNo> {
        let s = self.swap.slots[slot].as_ref().expect("a leaf is there");
        s.block.filter(|_| !s.dirty && s.pending.iter().all(|x| runs(*x)))
    }

    /// A leaf goes to the temporary file, as it is
    pub fn swap_out(&mut self, parent: PageId, idx: usize) -> PgResult<()> {
        let Body::Inner { children, .. } = &self.page(parent).body else { unreachable!() };
        let Downlink::Mem(pid) = children[idx] else { return Ok(()) };
        let p = self.page(pid);
        let Body::Leaf(items) = &p.body else { return Ok(()) };
        let data = swapped_image(items);
        let (block, dirty, pending) = (p.block, p.dirty, p.pending.clone());
        #[cfg(test)]
        super::may_write()?;
        let slot = self.swap.put(&data, block, dirty, pending)?;
        self.let_go(parent, idx, Downlink::Swap(slot));
        Ok(())
    }

    /// Get about `want` leaves out of the memory that nobody has used for a
    /// while: the second time sweep() finds them like that. `settled`: is
    /// this version the one that everybody sees? Returns how many went
    pub fn sweep(&mut self, want: usize, settled: &dyn Fn(&LeafTuple) -> bool) -> PgResult<usize> {
        let (mut leaves, mut inner) = (vec![], vec![]);
        let mut roots: Vec<(TreeId, Downlink)> = self.trees.values().map(|t| (t.id, t.root)).collect();
        roots.sort_unstable_by_key(|t| t.0);
        let mut stack = vec![];
        for (_, root) in roots {
            stack.extend(if let Downlink::Mem(p) = root { Some(p) } else { None });
            while let Some(pid) = stack.pop() {
                let Body::Inner { level, children, .. } = &self.page(pid).body else { continue };
                for (i, c) in children.iter().enumerate() {
                    if let Downlink::Mem(c) = c {
                        if *level == 1 {
                            leaves.push((pid, i, *c));
                        } else {
                            stack.push(*c);
                            inner.push((pid, i, *c));
                        }
                    }
                }
            }
        }
        let mut gone = 0;
        let n = leaves.len();
        let mut left = vec![true; n];
        for k in 0..n * 2 {
            if gone >= want {
                break;
            }
            let at = (self.hand + k) % n;
            let (parent, idx, pid) = leaves[at];
            if !left[at] || self.page(pid).hot.swap(false, Relaxed) {
                continue;
            }
            let p = self.page(pid);
            match p.block {
                Some(b) if !p.dirty && p.pending.is_empty() && matches!(&p.body, Body::Leaf(items) if items.iter().all(settled)) => self.evict_child(parent, idx, b),
                _ => self.swap_out(parent, idx)?,
            }
            left[at] = false;
            gone += 1;
            if gone >= want {
                self.hand = at + 1;
            }
        }
        // (from the bottom up: those above may have nothing in memory then)
        for (parent, idx, pid) in inner.into_iter().rev() {
            let p = self.page(pid);
            if let Some(b) = p.block
                && !p.dirty
                && matches!(&p.body, Body::Inner { children, .. } if children.iter().all(|c| matches!(c, Downlink::Disk(_))))
            {
                self.evict_child(parent, idx, b);
                gone += 1;
            }
        }
        Ok(gone)
    }

    /// The keys between which a page has its own: from the first one on, and
    /// before the second one
    pub fn bounds(&self, path: &[(PageId, usize)]) -> (Option<Key>, Option<Key>) {
        let keys = |pid| match &self.page(pid).body {
            Body::Inner { keys, .. } => keys,
            Body::Leaf(_) => unreachable!(),
        };
        let lo = path.iter().rev().find(|(_, i)| *i > 0).map(|(p, i)| keys(*p)[i - 1].clone());
        let hi = path.iter().rev().find_map(|(p, i)| keys(*p).get(*i).cloned());
        (lo, hi)
    }

    /// Take dead tuples out of a leaf. The page is as dirty as before: its
    /// image has none of them, or else it has changed since.
    pub fn clean_leaf(&mut self, leaf: PageId, is_dead: &dyn Fn(&LeafTuple) -> bool) {
        if !matches!(&self.page(leaf).body, Body::Leaf(items) if items.iter().any(is_dead)) {
            return;
        }
        // (to measure the whole page again takes longer than all the rest)
        let mut filled = self.page(leaf).size();
        let p = self.page_mut(leaf);
        let Body::Leaf(items) = &mut p.body else { unreachable!() };
        items.retain(|t| {
            let dead = is_dead(t);
            if dead {
                filled -= t.taken();
            }
            !dead
        });
        *p.filled.get_mut() = filled;
    }

    /// A page goes, and with the next checkpoint its block
    fn discard(&mut self, tree: TreeId, pid: PageId) -> Body {
        let block = self.page(pid).block;
        if let Some(b) = block {
            self.trees.get_mut(&tree).expect("tree").file.release(b);
        }
        let body = std::mem::replace(&mut self.page_mut(pid).body, Body::Leaf(vec![]));
        self.free_page(pid);
        body
    }

    /// Take child `idx` and a key beside it out of an inner page
    fn unlink(&mut self, parent: PageId, idx: usize) -> Key {
        let p = self.page_mut(parent);
        p.dirty = true;
        let Body::Inner { keys, children, .. } = &mut p.body else { unreachable!() };
        children.remove(idx);
        let sep = keys.remove(idx.saturating_sub(1));
        if let Some(v) = self.unions.get_mut(&parent) {
            v.remove(idx);
        }
        sep
    }

    /// Put child `idx + 1` of an inner page into child `idx`, if the two fill
    /// no more than `most`
    fn join_children(&mut self, tree: TreeId, parent: PageId, idx: usize, most: usize) -> PgResult<bool> {
        let (left, right) = (self.child(tree, parent, idx)?, self.child(tree, parent, idx + 1)?);
        let between = match (&self.page(left).body, &self.page(parent).body) {
            (Body::Inner { .. }, Body::Inner { keys, .. }) => codec::encoded_len(&keys[idx]),
            _ => 0,
        };
        if self.page(left).size() + self.page(right).size() + between > most {
            return Ok(false);
        }
        let sep = self.unlink(parent, idx + 1);
        let from = self.discard(tree, right);
        self.unions.remove(&left);
        if let Some(v) = self.unions.get_mut(&parent) {
            v[idx] = None;
        }
        let p = self.page_mut(left);
        p.dirty = true;
        match (&mut p.body, from) {
            (Body::Leaf(a), Body::Leaf(b)) => a.extend(b),
            (Body::Inner { keys, children, .. }, Body::Inner { keys: k, children: c, .. }) => {
                keys.push(sep);
                keys.extend(k);
                children.extend(c);
            }
            _ => unreachable!("pages side by side have the same level"),
        }
        Ok(true)
    }

    /// Take as many tuples as fit from the leaf `idx + 1` of an inner page to
    /// the one before it
    fn fill_leaf(&mut self, tree: TreeId, parent: PageId, idx: usize) -> PgResult<()> {
        let (left, right) = (self.child(tree, parent, idx)?, self.child(tree, parent, idx + 1)?);
        let (Body::Leaf(items), Body::Inner { keys, .. }) = (&self.page(right).body, &self.page(parent).body) else { return Ok(()) };
        let (mut size, mut n) = (self.page(left).size(), 0);
        while let Some(t) = items.get(n).filter(|t| size + t.taken() <= PACKED) {
            size += t.taken();
            n += 1;
        }
        // (a little is not worth writing both; and the new key between the
        // two has to fit)
        if size - self.page(left).size() < PAGE_USABLE / 20 || n >= items.len() {
            return Ok(());
        }
        let sep = items[n].key.clone();
        if self.page(parent).size() + codec::encoded_len(&sep) > PAGE_USABLE + codec::encoded_len(&keys[idx]) {
            return Ok(());
        }
        let p = self.page_mut(right);
        p.dirty = true;
        let Body::Leaf(items) = &mut p.body else { unreachable!() };
        let moved: Vec<LeafTuple> = items.drain(..n).collect();
        let p = self.page_mut(left);
        p.dirty = true;
        let Body::Leaf(items) = &mut p.body else { unreachable!() };
        items.extend(moved);
        let p = self.page_mut(parent);
        p.dirty = true;
        let Body::Inner { keys, .. } = &mut p.body else { unreachable!() };
        keys[idx] = sep;
        if let Some(v) = self.unions.get_mut(&parent) {
            (v[idx], v[idx + 1]) = (None, None);
        }
        Ok(())
    }

    /// btree_try_merge_pages(): a page that has little left in it goes into
    /// one beside it, and so on upward. An empty one goes in any case.
    /// `path` leads to the page
    pub fn merge(&mut self, tree: TreeId, mut path: Vec<(PageId, usize)>, mut pid: PageId) -> PgResult<()> {
        while let Some((parent, idx)) = path.pop() {
            if self.page(pid).size() >= SPARSE {
                return Ok(());
            }
            let Body::Inner { children, .. } = &self.page(parent).body else { unreachable!() };
            let here = |i: usize| matches!(children.get(i), Some(Downlink::Mem(_)));
            let n = children.len();
            if n > 1 {
                let left = idx.checked_sub(1);
                let right = (idx + 1 < n).then_some(idx);
                // (rather the one that is in memory)
                let sides = if left.is_some_and(here) || !here(idx + 1) { [left, right] } else { [right, left] };
                if matches!(&self.page(pid).body, Body::Leaf(items) if items.is_empty()) {
                    self.unlink(parent, idx);
                    self.discard(tree, pid);
                } else {
                    let mut done = false;
                    for i in sides.into_iter().flatten() {
                        done = done || self.join_children(tree, parent, i, MERGED)?;
                    }
                    if !done {
                        return Ok(());
                    }
                }
            }
            pid = parent;
        }
        self.lower(tree)
    }

    /// A root with a single child is not needed
    fn lower(&mut self, tree: TreeId) -> PgResult<()> {
        while let Downlink::Mem(root) = self.trees[&tree].root
            && let Body::Inner { children, .. } = &self.page(root).body
            && let [only] = children[..]
        {
            self.trees.get_mut(&tree).expect("tree").root = only;
            self.discard(tree, root);
        }
        Ok(())
    }

    /// Fill the leaves below one inner page, the one that `from` leads to.
    /// Returns where the next one starts. `is_dead`: see insert()
    pub fn pack(&mut self, tree: TreeId, from: Option<&Key>, is_dead: &dyn Fn(&LeafTuple) -> bool) -> PgResult<Option<Key>> {
        let (mut path, leaf) = match from {
            Some(k) => self.descend(tree, k)?,
            None => {
                let (mut path, mut pid) = (vec![], self.root_page(tree)?);
                while let Body::Inner { .. } = self.page(pid).body {
                    path.push((pid, 0));
                    pid = self.child(tree, pid, 0)?;
                }
                (path, pid)
            }
        };
        self.clean_leaf(leaf, is_dead);
        let Some((parent, _)) = path.pop() else { return Ok(None) };
        let next = self.bounds(&path).1;
        let count = |bt: &Btrees| if let Body::Inner { children, .. } = &bt.page(parent).body { children.len() } else { unreachable!() };
        let mut i = 0;
        while i < count(self) {
            let c = self.child(tree, parent, i)?;
            self.clean_leaf(c, is_dead);
            if i + 1 < count(self) {
                let c = self.child(tree, parent, i + 1)?;
                self.clean_leaf(c, is_dead);
                if self.join_children(tree, parent, i, PACKED)? {
                    continue;
                }
                self.fill_leaf(tree, parent, i)?;
            }
            i += 1;
        }
        self.merge(tree, path, parent)?;
        Ok(next)
    }

    /// Copy a block to a free one for the running checkpoint
    pub fn move_block(&mut self, tree: TreeId, block: BlockNo) -> PgResult<BlockNo> {
        let mut buf = vec![0u8; BLCKSZ];
        let f = self.trees[&tree].file.file.as_ref().ok_or_else(|| corrupt("tree has no storage file"))?;
        f.read_exact_at(&mut buf, block as u64 * BLCKSZ as u64).map_err(io_err)?;
        if deserialize_page(&buf).is_none() {
            return Err(corrupt(&format!("tree {tree} block {block}")));
        }
        let b = self.write_new(tree, &buf)?;
        self.trees.get_mut(&tree).expect("tree").file.release(block);
        Ok(b)
    }

    /// Split an overfull page and propagate separators upward.
    /// (`append` is that of the insert before)
    fn split(&mut self, tree: TreeId, mut path: Vec<(PageId, usize)>, mut pid: PageId) -> PgResult<()> {
        let append = std::mem::take(&mut self.append);
        loop {
            let (sep, right_body) = {
                let p = self.page_mut(pid);
                p.dirty = true;
                match &mut p.body {
                    Body::Leaf(items) => {
                        // split by size, so both halves fit
                        let total: usize = items.iter().map(LeafTuple::taken).sum();
                        let most = append.map_or(total / 2, |share| (total as f64 * share) as usize);
                        let mut acc = 0;
                        let mut at = items.len() / 2;
                        for (i, t) in items.iter().enumerate() {
                            acc += t.taken();
                            if acc >= most {
                                at = (i + 1).clamp(1, items.len() - 1);
                                break;
                            }
                        }
                        let at = fitting(at, items.len(), |a, b| items[a..b].iter().map(LeafTuple::taken).sum());
                        let right = items.split_off(at);
                        (right[0].key.clone(), Body::Leaf(right))
                    }
                    Body::Inner { level, keys, children } => {
                        let mid = if append.is_some() { (keys.len() * 9 / 10).min(keys.len().saturating_sub(2)) } else { keys.len() / 2 };
                        // (key `mid` goes up)
                        let size = |a: usize, b: usize| 4 * (b - a + 1) + keys[a..b].iter().map(|k| codec::encoded_len(k)).sum::<usize>();
                        let mid = fitting(mid, keys.len() - 1, |a, b| if a == 0 { size(0, b) } else { size(a + 1, keys.len()) });
                        let right_keys = keys.split_off(mid + 1);
                        let sep = keys.pop().unwrap();
                        let right_children = children.split_off(mid + 1);
                        (sep, Body::Inner { level: *level, keys: right_keys, children: right_children })
                    }
                }
            };
            let level = match &self.page(pid).body {
                Body::Leaf(_) => 0,
                Body::Inner { level, .. } => *level,
            };
            self.unions.remove(&pid);
            let right = self.alloc_page(Page::new(right_body, None));
            match path.pop() {
                None => {
                    // split the root: the tree grows by one level
                    let new_root = self.alloc_page(Page::new(Body::Inner { level: level + 1, keys: vec![sep], children: vec![Downlink::Mem(pid), Downlink::Mem(right)] }, None));
                    self.trees.get_mut(&tree).unwrap().root = Downlink::Mem(new_root);
                    return Ok(());
                }
                Some((parent, idx)) => {
                    let p = self.page_mut(parent);
                    p.dirty = true;
                    if let Body::Inner { keys, children, .. } = &mut p.body {
                        keys.insert(idx, sep);
                        children.insert(idx + 1, Downlink::Mem(right));
                    }
                    if let Some(v) = self.unions.get_mut(&parent) {
                        v[idx] = None;
                        v.insert(idx + 1, None);
                    }
                    if self.page(parent).size() <= PAGE_USABLE {
                        return Ok(());
                    }
                    pid = parent;
                }
            }
        }
    }

    // ------------------------------------------------------------------
    // Checkpoint support
    // ------------------------------------------------------------------

    /// Take the inner structure for a copy-on-write checkpoint walk.
    pub fn body(&self, pid: PageId) -> &Body {
        &self.page(pid).body
    }

    pub fn body_mut(&mut self, pid: PageId) -> &mut Body {
        &mut self.page_mut(pid).body
    }

    /// Allocate a block for the running checkpoint (never one used by the
    /// latest checkpoint image).
    pub fn alloc_block(&mut self, tree: TreeId) -> BlockNo {
        let f = &mut self.trees.get_mut(&tree).unwrap().file;
        let b = match f.free.pop() {
            Some(b) => b,
            None => {
                let b = f.nblocks;
                f.nblocks += 1;
                b
            }
        };
        f.allocated.insert(b);
        b
    }

    /// Write an image to a block of the running checkpoint
    pub fn write_new(&mut self, tree: TreeId, data: &[u8]) -> PgResult<BlockNo> {
        let b = self.alloc_block(tree);
        #[cfg(test)]
        let r = super::may_write().and_then(|()| self.write_block(tree, b, data));
        #[cfg(not(test))]
        let r = self.write_block(tree, b, data);
        if let Err(e) = r {
            // (nothing refers to it)
            self.trees.get_mut(&tree).expect("tree").file.release(b);
            return Err(e);
        }
        Ok(b)
    }

    /// Replace child `idx` of an inner page by its storage block (eviction).
    pub fn evict_child(&mut self, parent: PageId, idx: usize, block: BlockNo) {
        self.let_go(parent, idx, Downlink::Disk(block));
    }

    fn let_go(&mut self, parent: PageId, idx: usize, to: Downlink) {
        let old = if let Body::Inner { children, .. } = &mut self.page_mut(parent).body {
            std::mem::replace(&mut children[idx], to)
        } else {
            unreachable!()
        };
        if let Downlink::Mem(p) = old {
            self.free_page(p);
        }
    }
}

pub fn serialize_leaf(items: &[(&Key, &Row)], ckpt: u32) -> Vec<u8> {
    let mut b = Vec::with_capacity(BLCKSZ);
    codec::put_u32(&mut b, MAGIC);
    codec::put_u16(&mut b, FLAG_LEAF);
    codec::put_u16(&mut b, 0);
    codec::put_u16(&mut b, items.len() as u16);
    codec::put_u16(&mut b, 0);
    codec::put_u32(&mut b, ckpt);
    for (k, r) in items {
        codec::encode_row(&mut b, k);
        codec::encode_row(&mut b, r);
    }
    finish_page(b)
}

pub fn serialize_inner(level: u16, keys: &[Key], blocks: &[BlockNo], ckpt: u32) -> Vec<u8> {
    let mut b = Vec::with_capacity(BLCKSZ);
    codec::put_u32(&mut b, MAGIC);
    codec::put_u16(&mut b, 0);
    codec::put_u16(&mut b, level);
    codec::put_u16(&mut b, keys.len() as u16);
    codec::put_u16(&mut b, 0);
    codec::put_u32(&mut b, ckpt);
    codec::put_u32(&mut b, blocks[0]);
    for (k, c) in keys.iter().zip(&blocks[1..]) {
        codec::encode_row(&mut b, k);
        codec::put_u32(&mut b, *c);
    }
    finish_page(b)
}

/// A leaf with all that it has in memory
fn swapped_image(items: &[LeafTuple]) -> Vec<u8> {
    let mut b = Vec::with_capacity(BLCKSZ * 2);
    codec::put_u32(&mut b, items.len() as u32);
    for t in items {
        codec::put_u64(&mut b, t.hdr.xact);
        codec::put_u64(&mut b, t.hdr.undo);
        codec::put_u32(&mut b, t.reserve);
        b.push(t.hdr.deleted as u8);
        codec::encode_row(&mut b, &t.key);
        codec::encode_row(&mut b, &t.row);
    }
    b
}

fn swapped_leaf(b: &[u8]) -> Option<Vec<LeafTuple>> {
    let mut r = Reader::new(b);
    (0..r.u32()?)
        .map(|_| {
            let (xact, undo, reserve, deleted) = (r.u64()?, r.u64()?, r.u32()?, r.u8()? != 0);
            Some(LeafTuple { key: codec::decode_row(&mut r)?, hdr: TupleHdr { xact, deleted, undo }, row: codec::decode_row(&mut r)?, reserve })
        })
        .collect()
}

fn finish_page(mut b: Vec<u8>) -> Vec<u8> {
    assert!(b.len() <= BLCKSZ - 4, "page image overflow: {} bytes", b.len());
    b.resize(BLCKSZ - 4, 0);
    let crc = codec::crc32c(&b);
    codec::put_u32(&mut b, crc);
    b
}

fn deserialize_page(buf: &[u8]) -> Option<Body> {
    if buf.len() != BLCKSZ {
        return None;
    }
    let crc = u32::from_le_bytes(buf[BLCKSZ - 4..].try_into().ok()?);
    if crc != codec::crc32c(&buf[..BLCKSZ - 4]) {
        return None;
    }
    let mut r = Reader::new(&buf[..BLCKSZ - 4]);
    if r.u32()? != MAGIC {
        return None;
    }
    let flags = r.u16()?;
    let level = r.u16()?;
    let n = r.u16()? as usize;
    r.u16()?;
    r.u32()?;
    if flags & FLAG_LEAF != 0 {
        let mut items = Vec::with_capacity(n);
        for _ in 0..n {
            let key = codec::decode_row(&mut r)?;
            let row = codec::decode_row(&mut r)?;
            items.push(LeafTuple::new(key, TupleHdr::frozen(), row));
        }
        Some(Body::Leaf(items))
    } else {
        let mut children = vec![Downlink::Disk(r.u32()?)];
        let mut keys = Vec::with_capacity(n);
        for _ in 0..n {
            keys.push(codec::decode_row(&mut r)?);
            children.push(Downlink::Disk(r.u32()?));
        }
        Some(Body::Inner { level, keys, children })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Datum;
    use std::collections::BTreeMap;

    fn tup(k: i64, pad: usize) -> LeafTuple {
        LeafTuple::new(vec![Datum::Int8(k)], TupleHdr::frozen(), vec![Datum::Int8(k), Datum::Text("x".repeat(pad))])
    }

    /// Large and small rows, and rows that grow right after one came at the
    /// end: no page may have more than fits
    #[test]
    fn splits_of_large_rows() {
        let mut bt = Btrees::new(None);
        bt.create_tree(1).unwrap();
        let text = |k: i64, pad: usize| vec![Datum::Text(format!("{k:08}{}", "k".repeat(pad)))];
        let mut x: i64 = 4711;
        let mut next = |n: i64| {
            x = (x * 1103515245 + 12345) % 2147483648;
            x / 65536 % n
        };
        let mut keys = vec![];
        for i in 0..6000 {
            let at = if next(3) == 0 { next(1_000_000) } else { 1_000_000 + i };
            let key = text(at, if next(20) == 0 { next(2000) as usize } else { 5 });
            if bt.get(1, &key).unwrap().is_none() {
                let pad = if next(4) == 0 { next(1900) as usize } else { next(60) as usize };
                bt.insert(1, LeafTuple::new(key.clone(), TupleHdr::frozen(), vec![Datum::Text("x".repeat(pad))]), &|_| false).unwrap();
                keys.push(key);
            }
            let key = keys[next(keys.len() as i64) as usize].clone();
            let l = bt.locate(1, &key).unwrap();
            let t = LeafTuple::new(key.clone(), TupleHdr::frozen(), vec![Datum::Text("y".repeat(next(2000) as usize))]);
            bt.replace(l.leaf, l.pos.unwrap(), t);
            if bt.overfull(l.leaf) {
                bt.refit(1, &key, &|_| false).unwrap();
            }
        }
        for p in bt.pages.iter().flatten() {
            assert_eq!(p.size(), p.count());
            assert!(p.size() <= PAGE_USABLE, "{}", p.size());
        }
        let mut n = 0;
        bt.for_each(1, &mut |_| n += 1).unwrap();
        assert_eq!(n, keys.len());
    }

    #[test]
    fn insert_split_scan_against_model() {
        let mut bt = Btrees::new(None);
        bt.create_tree(1).unwrap();
        let mut model = BTreeMap::new();
        // pseudo-random order
        let mut x: i64 = 12345;
        for _ in 0..5000 {
            x = (x * 1103515245 + 12345) % 2147483648;
            let k = x % 20000;
            if bt.get(1, &[Datum::Int8(k)]).unwrap().is_none() {
                bt.insert(1, tup(k, (k % 50) as usize), &|_| false).unwrap();
                model.insert(k, ());
            } else if k % 3 == 0 {
                bt.remove(1, &[Datum::Int8(k)]).unwrap();
                model.remove(&k);
            }
        }
        // ascending keys, which fill the pages, and tuples that grow
        for k in 20000..24000 {
            bt.insert(1, tup(k, 30), &|_| false).unwrap();
            model.insert(k, ());
        }
        for k in (0..24000).step_by(3) {
            let l = bt.locate(1, &[Datum::Int8(k)]).unwrap();
            if let Ok(i) = l.pos {
                bt.replace(l.leaf, i, tup(k, 80));
                bt.refit(1, &[Datum::Int8(k)], &|_| false).unwrap();
            }
        }
        // the sizes that are remembered are right
        for p in bt.pages.iter().flatten() {
            assert_eq!(p.size(), p.count());
            assert!(p.size() <= PAGE_USABLE);
        }
        let mut keys = vec![];
        bt.for_each(1, &mut |t| keys.push(t.key[0].as_i64().unwrap())).unwrap();
        assert_eq!(keys, model.keys().copied().collect::<Vec<_>>());
        assert!(bt.page_count() > 10, "tree should have split");
    }

    #[test]
    fn page_roundtrip() {
        let k1 = vec![Datum::Int4(1)];
        let r1 = vec![Datum::Int4(1), Datum::Text("a".into())];
        let img = serialize_leaf(&[(&k1, &r1)], 7);
        match deserialize_page(&img).unwrap() {
            Body::Leaf(items) => assert_eq!(items[0].row, r1),
            _ => panic!(),
        }
        let mut bad = img.clone();
        bad[20] ^= 1;
        assert!(deserialize_page(&bad).is_none(), "checksum must catch corruption");
    }
}
