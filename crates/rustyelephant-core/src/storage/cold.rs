//! Rows in Vortex files, under the transactions of the row store.
//!
//! A table can keep most of its rows in columnar files. Vortex files do not
//! change, and know nothing of transactions; both are taken care of by one
//! rule: **only rows that every snapshot sees go to a file**. Such a row has
//! one version, committed before the oldest snapshot, so whether it lies in
//! the tree or in a file makes no difference to anybody, and moving it needs
//! no transaction:
//!
//! * [`Storage::freeze`] moves rows from the tree to a new file. The file is
//!   written and synced without the storage lock. Then, under the lock, the
//!   rows that did not change meanwhile leave the tree. The others are dead
//!   in the file from the start.
//! * A write to a row in a file first moves it back ([`Inner::thaw`]): it is
//!   dead in the file and a frozen tuple in the tree, and what follows is an
//!   ordinary write with its undo record, lock and WAL. Row locks do not
//!   need the row in the tree, as they are kept by key.
//!
//! So a key is in the tree or alive in one file, never both. A reader takes,
//! under the lock, its versions from the tree and the list of files with
//! their dead rows, both of the same moment. It reads the files without the
//! lock: they do not change, and are deleted only when nobody has them.
//!
//! The list of files is part of the checkpoint (control file). Between
//! checkpoints the WAL says what moved. A file is deleted only after the
//! next checkpoint, as recovery starts from the one before.

use super::codec::cmp_keys as cmp;
use super::*;
use crate::types::Datum;
use crate::vector::{columns_of, file_error, value};
use rustyelephant_columnar::{self as columnar, Column, Field, Kind, Values};
use std::ops::Range;
use std::sync::Arc;

/// Rows of a file at most: what one step of freeze() holds in memory, and
/// moves under the lock
pub const FILE_ROWS: usize = 1 << 18;
/// Fewer rows than this are not worth a file
pub const MIN_ROWS: usize = 4096;
/// Rows that are read at once to get at one of them
const BLOCK: u64 = 1024;
/// So many new rows in a tree make it due for freeze()
const DUE: u64 = 1 << 17;
/// So many files that are not used any more make a checkpoint worth it
const DOOMED: usize = 64;

/// How a table's rows are kept in files
#[derive(Debug, Clone, PartialEq)]
pub struct Spec {
    pub kinds: Vec<Kind>,
    /// the columns of the primary key; None: a hidden number
    pub key: Option<Vec<usize>>,
}

/// A set of rows of a file
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Bits(Vec<u64>);

impl Bits {
    fn new(n: u64) -> Bits {
        Bits(vec![0; n.div_ceil(64) as usize])
    }
    pub fn has(&self, i: u64) -> bool {
        self.0[i as usize / 64] >> (i % 64) & 1 == 1
    }
    fn set(&mut self, i: u64) {
        self.0[i as usize / 64] |= 1 << (i % 64);
    }
    fn count(&self) -> u64 {
        self.0.iter().map(|w| w.count_ones() as u64).sum()
    }
}

/// The keys of a file's rows, in their order
enum Keys {
    Ints(Vec<i64>, Kind),
    Any(Vec<Key>),
}

fn int_datum(v: i64, k: Kind) -> Datum {
    match k {
        Kind::Int2 => Datum::Int2(v as i16),
        Kind::Int4 => Datum::Int4(v as i32),
        _ => Datum::Int8(v),
    }
}

impl Keys {
    fn len(&self) -> usize {
        match self {
            Keys::Ints(v, _) => v.len(),
            Keys::Any(v) => v.len(),
        }
    }
    fn get(&self, i: usize) -> Key {
        match self {
            Keys::Ints(v, k) => vec![int_datum(v[i], *k)],
            Keys::Any(v) => v[i].clone(),
        }
    }
    /// The first row for which `before` is false; it is true for those
    /// before that row
    fn partition(&self, before: impl Fn(&[Datum]) -> bool) -> u64 {
        let (mut lo, mut hi) = (0, self.len());
        while lo < hi {
            let mid = (lo + hi) / 2;
            let b = match self {
                Keys::Ints(v, k) => before(&[int_datum(v[mid], *k)]),
                Keys::Any(v) => before(&v[mid]),
            };
            if b { lo = mid + 1 } else { hi = mid }
        }
        lo as u64
    }
}

pub struct ColdFile {
    pub no: u64,
    pub path: PathBuf,
    pub file: columnar::File,
    pub rows: u64,
    key: Option<Vec<usize>>,
    first: Key,
    last: Key,
    /// read when a row is looked for by its key
    keys: Mutex<Option<Arc<Keys>>>,
    /// the rows read last to get at one of them
    block: Mutex<Option<(u64, Arc<Vec<(Key, Row)>>)>>,
}

impl std::fmt::Debug for ColdFile {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "ColdFile({})", self.path.display())
    }
}

/// What the control file and the WAL say of a file
#[derive(Debug, Clone, PartialEq)]
pub struct FileInfo {
    pub no: u64,
    pub rows: u64,
    pub key: Option<Vec<usize>>,
    pub first: Key,
    pub last: Key,
    pub dead: Bits,
}

impl FileInfo {
    pub fn encode(&self, out: &mut Vec<u8>) {
        codec::put_u64(out, self.no);
        codec::put_u64(out, self.rows);
        match &self.key {
            None => out.push(0),
            Some(k) => {
                out.push(1);
                codec::put_u16(out, k.len() as u16);
                k.iter().for_each(|&c| codec::put_u16(out, c as u16));
            }
        }
        codec::encode_row(out, &self.first);
        codec::encode_row(out, &self.last);
        let n = self.dead.count();
        // a list if that is shorter
        if n * 32 < self.rows {
            out.push(0);
            codec::put_u32(out, n as u32);
            (0..self.rows).filter(|&i| self.dead.has(i)).for_each(|i| codec::put_u32(out, i as u32));
        } else {
            out.push(1);
            self.dead.0.iter().for_each(|&w| codec::put_u64(out, w));
        }
    }

    pub fn decode(r: &mut Reader) -> Option<FileInfo> {
        let (no, rows) = (r.u64()?, r.u64()?);
        let key = match r.u8()? {
            0 => None,
            _ => Some((0..r.u16()?).map(|_| r.u16().map(usize::from)).collect::<Option<Vec<_>>>()?),
        };
        let (first, last) = (codec::decode_row(r)?, codec::decode_row(r)?);
        let mut dead = Bits::new(rows);
        if r.u8()? == 0 {
            for _ in 0..r.u32()? {
                let i = r.u32()? as u64;
                (i < rows).then(|| dead.set(i))?;
            }
        } else {
            for w in &mut dead.0 {
                *w = r.u64()?;
            }
        }
        Some(FileInfo { no, rows, key, first, last, dead })
    }
}

fn file_path(dir: &Path, tree: TreeId, no: u64) -> PathBuf {
    dir.join("columnar").join(format!("{tree}.{no}.vortex"))
}

impl ColdFile {
    fn open(dir: &Path, tree: TreeId, i: &FileInfo) -> PgResult<ColdFile> {
        let path = file_path(dir, tree, i.no);
        let bad = |e| file_error(&path.to_string_lossy(), "reading", e);
        let file = columnar::File::open(&path).map_err(bad)?;
        if file.rows() != i.rows {
            return Err(PgError::new("XX001", format!("columnar file \"{}\" has {} rows instead of {}", path.display(), file.rows(), i.rows)));
        }
        Ok(ColdFile { no: i.no, file, rows: i.rows, key: i.key.clone(), first: i.first.clone(), last: i.last.clone(), keys: Mutex::default(), block: Mutex::default(), path })
    }

    pub fn error(&self, e: columnar::Error) -> PgError {
        file_error(&self.path.to_string_lossy(), "reading", e)
    }

    /// The table's columns: all but a hidden key
    pub fn width(&self) -> usize {
        self.file.fields().len() - self.key.is_none() as usize
    }

    fn key_fields(&self) -> Vec<usize> {
        self.key.clone().unwrap_or_else(|| vec![self.width()])
    }

    /// Rows with their keys, dead ones included
    fn read(&self, rows: Range<u64>) -> PgResult<Vec<(Key, Row)>> {
        let mut out = Vec::with_capacity((rows.end - rows.start) as usize);
        let (width, all) = (self.width(), (0..self.file.fields().len()).collect::<Vec<_>>());
        for b in self.file.rows_between(&all, rows).map_err(|e| self.error(e))? {
            crate::interrupt::check_for_interrupts()?;
            let b = b.map_err(|e| self.error(e))?;
            for i in 0..b.len {
                let row: Row = b.columns[..width].iter().map(|c| value(c, i)).collect();
                let key = match &self.key {
                    Some(k) => k.iter().map(|&c| row[c].clone()).collect(),
                    None => vec![value(&b.columns[width], i)],
                };
                out.push((key, row));
            }
        }
        Ok(out)
    }

    fn keys(&self) -> PgResult<Arc<Keys>> {
        let mut keys = self.keys.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(k) = &*keys {
            return Ok(k.clone());
        }
        let cols = self.key_fields();
        let kind = self.file.fields()[cols[0]].kind;
        let mut read = if cols.len() == 1 && matches!(kind, Kind::Int2 | Kind::Int4 | Kind::Int8) { Keys::Ints(vec![], kind) } else { Keys::Any(vec![]) };
        for b in self.file.scan(&cols, &[]).map_err(|e| self.error(e))? {
            let b = b.map_err(|e| self.error(e))?;
            match (&mut read, &b.columns[0]) {
                (Keys::Ints(v, _), Column { values: Values::Int2(x), .. }) => v.extend(x.iter().map(|&x| x as i64)),
                (Keys::Ints(v, _), Column { values: Values::Int4(x), .. }) => v.extend(x.iter().map(|&x| x as i64)),
                (Keys::Ints(v, _), Column { values: Values::Int8(x), .. }) => v.extend_from_slice(x),
                (Keys::Any(v), _) => v.extend((0..b.len).map(|i| b.columns.iter().map(|c| value(c, i)).collect::<Key>())),
                _ => unreachable!("a column of its kind"),
            }
        }
        Ok(keys.insert(Arc::new(read)).clone())
    }

    /// The number of the row with a key
    fn find(&self, key: &[Datum]) -> PgResult<Option<u64>> {
        if cmp(key, &self.first) == Ordering::Less || cmp(key, &self.last) == Ordering::Greater {
            return Ok(None);
        }
        let keys = self.keys()?;
        let i = keys.partition(|k| cmp(k, key) == Ordering::Less);
        Ok((i < self.rows && cmp(&keys.get(i as usize), key) == Ordering::Equal).then_some(i))
    }

    fn range(&self, r: &KeyRange) -> PgResult<Range<u64>> {
        if !r.may_overlap(Some(&self.first), Some(&self.last)) {
            return Ok(0..0);
        }
        let keys = self.keys()?;
        let lo = r.lo.as_ref().map_or(0, |(b, incl)| {
            keys.partition(|k| {
                let c = codec::cmp_prefix(k, b);
                c == Ordering::Less || !incl && c == Ordering::Equal
            })
        });
        let hi = r.hi.as_ref().map_or(self.rows, |(b, incl)| {
            keys.partition(|k| {
                let c = codec::cmp_prefix(k, b);
                c == Ordering::Less || *incl && c == Ordering::Equal
            })
        });
        Ok(lo..hi.max(lo))
    }

    /// One row. Its neighbors are kept: they are often asked for next.
    fn row(&self, i: u64) -> PgResult<(Key, Row)> {
        let start = i / BLOCK * BLOCK;
        let mut block = self.block.lock().unwrap_or_else(|p| p.into_inner());
        let rows = match &*block {
            Some((at, rows)) if *at == start => rows.clone(),
            _ => {
                let rows = Arc::new(self.read(start..(start + BLOCK).min(self.rows))?);
                block.insert((start, rows)).1.clone()
            }
        };
        Ok(rows[(i - start) as usize].clone())
    }
}

/// A file of a tree, and which of its rows are not there any more
#[derive(Debug, Clone)]
pub struct Entry {
    pub file: Arc<ColdFile>,
    pub dead: Arc<Bits>,
    pub live: u64,
}

impl Entry {
    fn open(dir: &Path, tree: TreeId, i: FileInfo) -> PgResult<Entry> {
        Ok(Entry { file: Arc::new(ColdFile::open(dir, tree, &i)?), live: i.rows - i.dead.count(), dead: Arc::new(i.dead) })
    }

    pub fn info(&self) -> FileInfo {
        let f = &self.file;
        FileInfo { no: f.no, rows: f.rows, key: f.key.clone(), first: f.first.clone(), last: f.last.clone(), dead: (*self.dead).clone() }
    }

    fn bury(&mut self, i: u64) {
        if !self.dead.has(i) {
            Arc::make_mut(&mut self.dead).set(i);
            self.live -= 1;
        }
    }

    fn find(&self, key: &[Datum]) -> PgResult<Option<u64>> {
        Ok(self.file.find(key)?.filter(|&i| !self.dead.has(i)))
    }

    /// The least and the greatest value of the keys' first column, also of
    /// rows that are dead by now
    pub(super) fn ends(&self, first: &mut Option<Datum>, last: &mut Option<Datum>) {
        let is = |a: &Datum, b: &Option<Datum>, o| b.as_ref().is_none_or(|b| crate::types::compare_datums(a, b) == o);
        if is(&self.file.first[0], first, Ordering::Less) {
            *first = Some(self.file.first[0].clone());
        }
        if is(&self.file.last[0], last, Ordering::Greater) {
            *last = Some(self.file.last[0].clone());
        }
    }

    pub(super) fn some_rows(&self) -> PgResult<Vec<Row>> {
        Ok(self.file.read(0..BLOCK.min(self.file.rows))?.into_iter().map(|r| r.1).collect())
    }

    /// Up to `n` of its rows in a range of keys, from its start or its end,
    /// in that order; and the key of the last one if there may be more
    fn rows_from(&self, range: &KeyRange, back: bool, n: usize) -> PgResult<(Vec<(Key, Row)>, Option<Key>)> {
        let (mut r, mut out) = (self.file.range(range)?, Vec::new());
        while !r.is_empty() && out.len() < n {
            let some = (n as u64).clamp(1, BLOCK).min(r.end - r.start);
            let part = if back { r.end - some..r.end } else { r.start..r.start + some };
            if back { r.end = part.start } else { r.start = part.end }
            // (few rows: they may be in the block that is at hand)
            let rows = if some <= 8 { part.clone().map(|i| self.file.row(i)).collect::<PgResult<Vec<_>>>()? } else { self.file.read(part.clone())? };
            let mut live: Vec<_> = part.zip(rows).filter(|(i, _)| !self.dead.has(*i)).map(|x| x.1).collect();
            if back {
                live.reverse();
            }
            out.append(&mut live);
        }
        let more = out.len() > n || !r.is_empty();
        out.truncate(n);
        let last = out.last().filter(|_| more).map(|r| r.0.clone());
        Ok((out, last))
    }

    /// Its rows, or those in a range of keys
    fn rows(&self, range: Option<&KeyRange>, out: &mut Vec<(Key, Row)>) -> PgResult<()> {
        let r = match range {
            Some(r) => self.file.range(r)?,
            None => 0..self.file.rows,
        };
        // a few rows: they may be in the block that is at hand
        if r.end - r.start <= 8 {
            for i in r.filter(|&i| !self.dead.has(i)) {
                out.push(self.file.row(i)?);
            }
            return Ok(());
        }
        let rows = self.file.read(r.clone())?;
        out.extend(r.zip(rows).filter(|(i, _)| !self.dead.has(*i)).map(|(_, x)| x));
        Ok(())
    }
}

/// The files of all trees
#[derive(Debug, Default)]
pub(super) struct Cold {
    pub trees: BTreeMap<TreeId, Vec<Entry>>,
    /// not used any more, but the current checkpoint may still name them
    doomed: Vec<Arc<ColdFile>>,
    next: u64,
    /// trees that freeze() is at work on
    busy: BTreeSet<TreeId>,
    /// does the control file say that there may be files? An older server
    /// must not open such a directory: it would miss rows
    pub announced: bool,
    /// rows written to each tree since it was last looked at
    fresh: HashMap<TreeId, u64>,
    due: Vec<TreeId>,
}

/// What a statement reads of a table that has files
pub struct View {
    /// the rows of the tree
    pub rows: Vec<Row>,
    pub files: Vec<Entry>,
}

/// Can the file give back exactly this value?
fn fits(d: &Datum, k: Kind) -> bool {
    match (d, k) {
        (Datum::Null, _) => true,
        (Datum::Bool(_), Kind::Bool) | (Datum::Int2(_), Kind::Int2) | (Datum::Int4(_), Kind::Int4) | (Datum::Int8(_), Kind::Int8) => true,
        (Datum::Float4(_), Kind::Float4) | (Datum::Float8(_), Kind::Float8) | (Datum::Text(_), Kind::Text) => true,
        (Datum::Numeric(n), Kind::Decimal { precision, scale }) => n.scale() == scale as u32 && n.unscaled(scale as u32).is_some_and(|v| v.unsigned_abs() < 10u128.pow(precision as u32)),
        // the files count from 1970
        (Datum::Date(v), Kind::Date) => *v != i32::MIN && v.checked_add(10_957).is_some(),
        (Datum::Timestamp(v), Kind::Timestamp) | (Datum::TimestampTz(v), Kind::TimestampTz) => *v != i64::MIN && v.checked_add(946_684_800_000_000).is_some(),
        _ => false,
    }
}

impl Spec {
    fn takes(&self, key: &Key, row: &Row) -> bool {
        row.len() == self.kinds.len()
            && row.iter().zip(&self.kinds).all(|(d, k)| fits(d, *k))
            && match &self.key {
                None => matches!(key.as_slice(), [Datum::Int8(_)]),
                // (a key equal to the row's, but written in another way, stays)
                Some(c) => key.len() == c.len() && codec::row_bytes(key) == codec::row_bytes(&c.iter().map(|&c| row[c].clone()).collect::<Vec<_>>()),
            }
    }

    fn fields(&self) -> Vec<Field> {
        let mut f: Vec<Field> = self.kinds.iter().enumerate().map(|(i, &kind)| Field { name: format!("c{i}"), kind }).collect();
        if self.key.is_none() {
            f.push(Field { name: "key".into(), kind: Kind::Int8 });
        }
        f
    }
}

impl Inner {
    /// Is there a tree whose rows can move? One whose drop is committed is
    /// kept for old snapshots, but the WAL has its end: what it said of the
    /// tree after that, recovery could not do.
    fn movable(&self, tree: TreeId) -> bool {
        self.bt.has_tree(tree) && !self.pending_drops.iter().any(|d| d.0 == tree)
    }

    pub(super) fn files(&self, tree: TreeId) -> Vec<Entry> {
        self.cold.trees.get(&tree).cloned().unwrap_or_default()
    }

    fn cold_find(&self, tree: TreeId, key: &[Datum]) -> PgResult<Option<(usize, u64)>> {
        for (n, e) in self.cold.trees.get(&tree).into_iter().flatten().enumerate() {
            if let Some(i) = e.find(key)? {
                return Ok(Some((n, i)));
            }
        }
        Ok(None)
    }

    /// Is the row in a file? Then all see it, and nobody is changing it.
    pub(super) fn is_cold(&self, tree: TreeId, key: &[Datum]) -> PgResult<bool> {
        Ok(self.cold_find(tree, key)?.is_some())
    }

    pub(super) fn cold_row(&self, tree: TreeId, key: &[Datum]) -> PgResult<Option<Row>> {
        match self.cold_find(tree, key)? {
            Some((n, i)) => Ok(Some(self.cold.trees[&tree][n].file.row(i)?.1)),
            None => Ok(None),
        }
    }

    /// Move a row from its file to the tree, if it is in one
    pub(super) fn thaw(&mut self, tree: TreeId, key: &[Datum]) -> PgResult<()> {
        let Some((n, i)) = self.cold_find(tree, key)? else { return Ok(()) };
        let e = &self.cold.trees[&tree][n];
        let (no, (key, row)) = (e.file.no, e.file.row(i)?);
        self.bt.insert(tree, LeafTuple::new(key.clone(), TupleHdr::frozen(), row.clone()), &|_| false)?;
        // on disk before the commit of what is done to the row, at the latest
        if let Some(w) = self.wal.as_mut() {
            w.append(&WalRecord::Thaw { tree, no, at: i, key, row });
        }
        self.bury(tree, n, i);
        Ok(())
    }

    fn bury(&mut self, tree: TreeId, n: usize, i: u64) {
        let files = self.cold.trees.get_mut(&tree).expect("a tree with files");
        files[n].bury(i);
        if files[n].live == 0 {
            let e = files.remove(n);
            self.cold.doomed.push(e.file);
        }
    }

    pub(super) fn drop_files(&mut self, tree: TreeId) {
        let gone = self.cold.trees.remove(&tree).into_iter().flatten().map(|e| e.file);
        self.cold.doomed.extend(gone);
    }

    /// After a checkpoint: files that it does not name go, unless somebody
    /// still reads them
    pub(super) fn delete_doomed(&mut self) {
        self.cold.doomed.retain(|f| {
            let read = Arc::strong_count(f) > 1;
            if !read {
                let _ = fs::remove_file(&f.path);
            }
            read
        });
        // what was read to find rows
        for e in self.cold.trees.values().flatten() {
            *e.file.keys.lock().unwrap_or_else(|p| p.into_inner()) = None;
            *e.file.block.lock().unwrap_or_else(|p| p.into_inner()) = None;
        }
    }

    /// Rows were committed to a tree
    pub(super) fn note_rows(&mut self, tree: TreeId, n: u64) {
        if self.dir.is_none() || tree == CATALOG_TREE {
            return;
        }
        let f = self.cold.fresh.entry(tree).or_insert(0);
        *f += n;
        if *f >= DUE {
            *f = 0;
            if !self.cold.due.contains(&tree) {
                self.cold.due.push(tree);
            }
        }
    }

    // ---- recovery ----

    pub(super) fn attach(&mut self, tree: TreeId, i: FileInfo) -> PgResult<()> {
        let dir = self.dir.clone().expect("a data directory");
        self.cold.next = self.cold.next.max(i.no + 1);
        let e = Entry::open(&dir, tree, i)?;
        self.cold.trees.entry(tree).or_default().push(e);
        Ok(())
    }

    pub(super) fn redo_freeze(&mut self, tree: TreeId, i: FileInfo) -> PgResult<()> {
        self.attach(tree, i)?;
        let e = self.cold.trees[&tree].last().expect("just attached").clone();
        let keys = e.file.keys()?;
        for i in (0..e.file.rows).filter(|&i| !e.dead.has(i)) {
            self.bt.remove(tree, &keys.get(i as usize))?;
        }
        Ok(())
    }

    pub(super) fn redo_thaw(&mut self, tree: TreeId, no: u64, at: u64, key: Key, row: Row) -> PgResult<()> {
        let Some(n) = self.cold.trees.get(&tree).and_then(|f| f.iter().position(|e| e.file.no == no)) else { return Ok(()) };
        if !self.cold.trees[&tree][n].dead.has(at) {
            self.bt.insert(tree, LeafTuple::new(key, TupleHdr::frozen(), row), &|_| false)?;
            self.bury(tree, n, at);
        }
        Ok(())
    }

    pub(super) fn redo_melt(&mut self, tree: TreeId, no: u64) -> PgResult<()> {
        let Some(e) = self.cold.trees.get(&tree).and_then(|f| f.iter().find(|e| e.file.no == no)).cloned() else { return Ok(()) };
        let rows = e.file.read(0..e.file.rows)?;
        self.melted(tree, &e, rows)
    }

    /// The rows of a file go back to the tree, and the file goes
    fn melted(&mut self, tree: TreeId, e: &Entry, rows: Vec<(Key, Row)>) -> PgResult<()> {
        for (_, (key, row)) in (0..).zip(rows).filter(|(i, _)| !e.dead.has(*i)) {
            self.bt.insert(tree, LeafTuple::new(key, TupleHdr::frozen(), row), &|_| false)?;
        }
        let files = self.cold.trees.get_mut(&tree).expect("a tree with files");
        files.retain(|x| x.file.no != e.file.no);
        self.cold.doomed.push(e.file.clone());
        Ok(())
    }

    /// Files that nothing names: a crash came before they were in use
    pub(super) fn delete_strays(&self, dir: &Path) {
        let used: BTreeSet<PathBuf> = self.cold.trees.values().flatten().map(|e| &e.file).chain(&self.cold.doomed).map(|f| f.path.clone()).collect();
        for f in fs::read_dir(dir.join("columnar")).into_iter().flatten().flatten() {
            if !used.contains(&f.path()) {
                let _ = fs::remove_file(f.path());
            }
        }
    }
}

/// Rows of the tree and rows of files, in the order of their keys
pub(super) fn merged(mut rows: Vec<(Key, Row)>, files: &[Entry], range: Option<&KeyRange>) -> PgResult<Vec<(Key, Row)>> {
    if files.is_empty() {
        return Ok(rows);
    }
    for e in files {
        e.rows(range, &mut rows)?;
    }
    if !rows.is_sorted_by(|a, b| cmp(&a.0, &b.0) != Ordering::Greater) {
        // (runs that are sorted: this merges them)
        rows.sort_by(|a, b| cmp(&a.0, &b.0));
    }
    Ok(rows)
}

/// Some rows of a range, from its start or its end: `rows` are those of the
/// tree, up to the key `last` if there may be more. The answer ends where the
/// first of all sources does.
pub(super) fn merged_some(mut rows: Vec<(Key, Row)>, last: Option<Key>, files: &[Entry], range: &KeyRange, back: bool, n: usize) -> PgResult<(Vec<(Key, Row)>, Option<Key>)> {
    if files.is_empty() {
        return Ok((rows, last));
    }
    let order = |a: &Key, b: &Key| if back { cmp(b, a) } else { cmp(a, b) };
    let mut ends: Vec<Key> = last.into_iter().collect();
    for e in files {
        let (some, last) = e.rows_from(range, back, n)?;
        rows.extend(some);
        ends.extend(last);
    }
    rows.sort_by(|a, b| order(&a.0, &b.0));
    let end = ends.into_iter().min_by(order);
    if let Some(end) = &end {
        rows.retain(|r| order(&r.0, end) != Ordering::Greater);
    }
    Ok((rows, end))
}

/// Marks a tree as worked on, until it is dropped
struct Busy<'a>(&'a Storage, TreeId);

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.0.lock().cold.busy.remove(&self.1);
        self.0.cv.notify_all();
    }
}

impl Storage {
    /// Trees that got many rows since this was last asked
    pub fn due(&self) -> Vec<TreeId> {
        std::mem::take(&mut self.lock().cold.due)
    }

    /// The files of a tree and the rows in them
    pub fn file_stats(&self, tree: TreeId) -> (usize, u64) {
        let g = self.lock();
        let f = g.cold.trees.get(&tree).map_or(&[][..], |v| v);
        (f.len(), f.iter().map(|e| e.live).sum())
    }

    /// What the transaction sees of a tree that has files, with the files
    /// yet to be read
    pub fn view(&self, txn: &Txn, tree: TreeId) -> PgResult<View> {
        let mut g = self.lock();
        let files = g.files(tree);
        let (bt, v) = g.split();
        let mut rows = Vec::new();
        bt.for_each(tree, &mut |t| rows.extend(v.read_version(t, txn.own(), txn.snapshot.get())))?;
        Ok(View { rows, files })
    }

    /// Does the tree have files, all with columns of these kinds?
    pub fn has_files(&self, tree: TreeId, kinds: &[Kind]) -> bool {
        let g = self.lock();
        g.cold.trees.get(&tree).is_some_and(|f| !f.is_empty() && f.iter().all(|e| e.file.width() == kinds.len() && e.file.file.fields().iter().zip(kinds).all(|(f, k)| f.kind == *k)))
    }

    fn work_on(&self, tree: TreeId) -> PgResult<Busy<'_>> {
        let mut g = self.lock();
        while !g.cold.busy.insert(tree) {
            crate::interrupt::check_for_interrupts()?;
            g = self.cv.wait_timeout(g, std::time::Duration::from_millis(100)).unwrap_or_else(|p| p.into_inner()).0;
        }
        Ok(Busy(self, tree))
    }

    /// Put files back into the tree: those that have lost many rows and
    /// small ones, whose rows then go to better files, or all.
    fn melt(&self, tree: TreeId, all: bool) -> PgResult<()> {
        let small = |e: &Entry| e.live < FILE_ROWS as u64 / 4;
        let files = self.lock().files(tree);
        let several = files.iter().filter(|e| small(e)).count() > 1;
        for f in files.iter().filter(|e| all || e.live * 4 < e.file.rows * 3 || several && small(e)).map(|e| &e.file) {
            // the file does not change, so it is read without the lock
            let rows = f.read(0..f.rows)?;
            let mut g = self.lock();
            if !g.movable(tree) {
                return Ok(());
            }
            let Some(e) = g.cold.trees.get(&tree).and_then(|v| v.iter().find(|e| e.file.no == f.no)).cloned() else { continue };
            if let Some(w) = g.wal.as_mut() {
                w.append(&WalRecord::Melt { tree, no: f.no });
                w.flush(true)?;
            }
            g.melted(tree, &e, rows)?;
        }
        Ok(())
    }

    /// The table has no use for files (any more)
    pub fn melt_all(&self, tree: TreeId) -> PgResult<()> {
        let _busy = self.work_on(tree)?;
        self.melt(tree, true)
    }

    /// Move the rows that every snapshot sees to files, if there are at
    /// least `min`. Returns how many went.
    pub fn freeze(&self, tree: TreeId, spec: &Spec, min: usize) -> PgResult<u64> {
        let Some(dir) = self.lock().dir.clone() else { return Ok(0) };
        let _busy = self.work_on(tree)?;
        self.melt(tree, false)?;
        let (mut after, mut moved) = (None, 0);
        loop {
            crate::interrupt::check_for_interrupts()?;
            let rows = self.settled(tree, spec, &after)?;
            if rows.len() < min.max(1) {
                return Ok(moved);
            }
            after = rows.last().map(|r| r.0.clone());
            moved += self.move_out(&dir, tree, spec, rows)?;
        }
    }

    /// Rows for a file: those that all see, after a key
    fn settled(&self, tree: TreeId, spec: &Spec, after: &Option<Key>) -> PgResult<Vec<(Key, Row)>> {
        let mut g = self.lock();
        let mut out = Vec::new();
        if !g.movable(tree) {
            return Ok(out);
        }
        let horizon = g.horizon();
        let range = KeyRange { lo: after.clone().map(|k| (k, false)), hi: None };
        let (bt, v) = g.split();
        bt.for_each_range_while(tree, &range, &mut |t| {
            if v.settled(t, horizon) && spec.takes(&t.key, &t.row) {
                out.push((t.key.clone(), t.row.clone()));
            }
            out.len() < FILE_ROWS
        })?;
        Ok(out)
    }

    fn move_out(&self, dir: &Path, tree: TreeId, spec: &Spec, rows: Vec<(Key, Row)>) -> PgResult<u64> {
        let no = {
            let mut g = self.lock();
            if !g.cold.announced {
                fs::create_dir_all(dir.join("columnar")).map_err(io_err)?;
                g.cold.announced = true;
                checkpoint_locked(&mut g)?;
            }
            g.cold.next += 1;
            g.cold.next - 1
        };
        let path = file_path(dir, tree, no);
        let fields = spec.fields();
        let mut failed = None;
        let written = columnar::create_durable(&path, &fields, |w| {
            for chunk in rows.chunks(65_536) {
                let hidden;
                let batch = if spec.key.is_none() {
                    hidden = chunk.iter().map(|(k, r)| r.iter().chain(k).cloned().collect()).collect::<Vec<Row>>();
                    columns_of(&hidden, &fields)
                } else {
                    columns_of(&chunk.iter().map(|r| r.1.clone()).collect::<Vec<Row>>(), &fields)
                };
                match batch {
                    Ok(b) => w.push(b)?,
                    Err(e) => {
                        failed = Some(e);
                        return Err(columnar::Error::Data(String::new()));
                    }
                }
            }
            Ok(())
        });
        if let Some(e) = failed {
            return Err(e);
        }
        written.map_err(|e| file_error(&path.to_string_lossy(), "writing", e))?;
        let info = FileInfo { no, rows: rows.len() as u64, key: spec.key.clone(), first: rows[0].0.clone(), last: rows[rows.len() - 1].0.clone(), dead: Bits::new(rows.len() as u64) };
        let mut e = Entry::open(dir, tree, info)?;

        let mut g = self.lock();
        let (horizon, movable) = (g.horizon(), g.movable(tree));
        for (i, (key, row)) in (0..).zip(&rows) {
            // changed since? (The versions of a tuple tell only until a
            // checkpoint freezes it, so its row is compared too.)
            let t = if movable { g.bt.get(tree, key)? } else { None };
            if !t.is_some_and(|t| g.versions().settled(&t, horizon) && codec::row_bytes(&t.row) == codec::row_bytes(row)) {
                e.bury(i);
            }
        }
        if e.live == 0 {
            drop(g);
            let _ = fs::remove_file(&path);
            return Ok(0);
        }
        if let Some(w) = g.wal.as_mut() {
            w.append(&WalRecord::Freeze { tree, file: e.info() });
            // (if this fails the file stays: the record may be on disk)
            w.flush(true)?;
        }
        for (_, (key, _)) in (0..).zip(&rows).filter(|(i, _)| !e.dead.has(*i)) {
            g.bt.remove(tree, key)?;
        }
        let live = e.live;
        g.cold.trees.entry(tree).or_default().push(e);
        // (recovery reads the files that the WAL has moves of)
        let useless = g.cold.doomed.iter().filter(|f| Arc::strong_count(f) == 1).count();
        if useless >= DOOMED || g.wal.as_ref().is_some_and(|w| w.size > g.opts.checkpoint_wal_bytes) {
            checkpoint_locked(&mut g)?;
        }
        Ok(live)
    }
}

impl Versions<'_> {
    /// Does every snapshot see this version of a row, now and later?
    fn settled(&self, t: &LeafTuple, horizon: Csn) -> bool {
        !t.hdr.deleted && matches!(self.xstate(t.hdr.xact), XState::Committed(c) if c <= horizon)
    }
}

