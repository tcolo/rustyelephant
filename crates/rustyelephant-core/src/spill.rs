//! Rows that do not fit in work_mem, in temporary files: what
//! src/backend/storage/file/buffile.c, utils/sort/tuplestore.c and
//! utils/sort/tuplesort.c do.
//!
//! Memory is counted as PostgreSQL counts it, by the sizes of its tuples, so
//! that the same queries go to disk. The rows take several times as much here
//! (memory.rs has the limit for that).
//!
//! A temporary file loses its name as soon as it is open, where the system
//! allows it: whatever happens to the server, nothing is left behind.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::adt::rangetypes::{Bound, MultirangeVal};
use crate::catalog::Row;
use crate::error::{PgError, PgResult};
use crate::exec::sort_cmp;
use crate::storage::codec::{self, Reader};
use crate::types::{ArrayVal, Datum, RecordVal, RegKind, RegName, RowDesc};
use std::cell::{Cell, RefCell};
use std::cmp::Ordering;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering as Atomic};
use std::sync::{Arc, Mutex, OnceLock};

// ----------------------------------------------------------------------
// Files (fd.c, buffile.c)
// ----------------------------------------------------------------------

static DIRECTORY: OnceLock<PathBuf> = OnceLock::new();
static NEXT: AtomicU64 = AtomicU64::new(0);

thread_local! {
    /// temp_file_limit in bytes, and what this session's files take
    static LIMIT: Cell<Option<u64>> = const { Cell::new(None) };
    static USED: RefCell<Arc<AtomicU64>> = RefCell::default();
}

/// The session whose statement runs on this thread from now on: what its
/// files take is counted here. (They can outlive the statement, and end on
/// another thread)
pub fn set_session(used: &Arc<AtomicU64>) {
    USED.with(|u| {
        if !Arc::ptr_eq(&u.borrow(), used) {
            *u.borrow_mut() = used.clone();
        }
    });
}

/// Both of these, for another thread
pub struct Limits(Option<u64>, Arc<AtomicU64>);

pub fn limits() -> Limits {
    Limits(LIMIT.get(), USED.with_borrow(|u| u.clone()))
}

pub fn set_limits(l: &Limits) {
    LIMIT.set(l.0);
    set_session(&l.1);
}

/// Where the files go: a data directory's own place for them. What an earlier
/// server left there is removed (RemovePgTempFiles())
pub fn set_directory(data: &Path) {
    let dir = data.join("pgsql_tmp");
    for f in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
        if f.file_name().to_string_lossy().starts_with("pgsql_tmp") {
            let _ = std::fs::remove_file(f.path());
        }
    }
    let _ = DIRECTORY.set(dir);
}

/// temp_file_limit, in kB
pub fn set_limit(kb: Option<u64>) {
    LIMIT.set(kb.map(|n| n * 1024));
}

fn failed(what: &str, e: std::io::Error) -> PgError {
    let full = e.kind() == std::io::ErrorKind::StorageFull;
    PgError::new(if full { "53100" } else { "58030" }, format!("could not {what} temporary file: {}", crate::engine::io_message(&e)))
}

/// Bytes that are written once, from the start to the end, and then read
/// from any place
struct TempFile {
    file: File,
    /// not written yet
    buf: Vec<u8>,
    written: u64,
    used: Arc<AtomicU64>,
    #[cfg_attr(unix, allow(dead_code))]
    path: PathBuf,
}

const BUFFER: usize = 1 << 16;
/// how much of each of many files is read at a time
const CHUNK: usize = 8192;

fn create_file() -> PgResult<(File, PathBuf)> {
    let dir = DIRECTORY.get().cloned().unwrap_or_else(crate::platform::temp_dir);
    let path = dir.join(format!("pgsql_tmp{}.{}", crate::platform::pid(), NEXT.fetch_add(1, Atomic::Relaxed)));
    let mut o = std::fs::OpenOptions::new();
    o.read(true).write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    let file = o.open(&path).or_else(|_| std::fs::create_dir_all(&dir).and_then(|()| o.open(&path))).map_err(|e| failed("create", e))?;
    #[cfg(unix)]
    std::fs::remove_file(&path).map_err(|e| failed("unlink", e))?;
    Ok((file, path))
}

impl TempFile {
    fn create() -> PgResult<TempFile> {
        let (file, path) = create_file()?;
        Ok(TempFile { file, buf: Vec::new(), written: 0, used: USED.with(|u| u.borrow().clone()), path })
    }

    fn write(&mut self, bytes: &[u8]) -> PgResult<()> {
        self.buf.extend_from_slice(bytes);
        if self.buf.len() >= BUFFER { self.flush() } else { Ok(()) }
    }

    fn flush(&mut self) -> PgResult<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        // FileWriteV()
        let n = self.buf.len() as u64;
        if let Some(limit) = LIMIT.get()
            && self.used.load(Atomic::Relaxed) + n > limit
        {
            return Err(PgError::new("53400", format!("temporary file size exceeds \"temp_file_limit\" ({}kB)", limit / 1024)));
        }
        crate::platform::FileExt::write_all_at(&self.file, &self.buf, self.written).map_err(|e| failed("write to", e))?;
        self.used.fetch_add(n, Atomic::Relaxed);
        self.written += n;
        self.buf.clear();
        // (a buffer for each of many files would be much)
        self.buf.shrink_to(0);
        crate::interrupt::check_for_interrupts()
    }

    fn read_at(&self, buf: &mut [u8], at: u64) -> PgResult<()> {
        crate::platform::FileExt::read_exact_at(&self.file, buf, at).map_err(|e| failed("read from", e))
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        self.used.fetch_sub(self.written, Atomic::Relaxed);
        crate::stats::temp_file(self.written);
        #[cfg(not(unix))]
        let _ = std::fs::remove_file(&self.path);
    }
}

/// A temporary file of the storage: what it holds belongs to no statement,
/// so no limit counts it
pub struct Scratch {
    file: File,
    #[cfg_attr(unix, allow(dead_code))]
    path: PathBuf,
}

impl Scratch {
    pub fn create() -> PgResult<Scratch> {
        let (file, path) = create_file()?;
        Ok(Scratch { file, path })
    }

    pub fn write_at(&self, buf: &[u8], at: u64) -> PgResult<()> {
        crate::platform::FileExt::write_all_at(&self.file, buf, at).map_err(|e| failed("write to", e))
    }

    pub fn read_at(&self, buf: &mut [u8], at: u64) -> PgResult<()> {
        crate::platform::FileExt::read_exact_at(&self.file, buf, at).map_err(|e| failed("read from", e))
    }
}

impl std::fmt::Debug for Scratch {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "Scratch({:?})", self.path)
    }
}

#[cfg(not(unix))]
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

// ----------------------------------------------------------------------
// Rows in a file
// ----------------------------------------------------------------------

/// What codec.rs does not keep, since tables have no such values
const T_REG: u8 = 200;
const T_RECORD: u8 = 201;
const T_ARRAY: u8 = 202;
const T_RANGE: u8 = 203;
const T_MULTIRANGE: u8 = 204;
/// so many NULLs one after the other
const T_NULLS: u8 = 205;

/// Is there something in it that codec.rs does not keep?
fn special(d: &Datum) -> bool {
    match d {
        Datum::Reg(..) | Datum::Record(_) | Datum::Array(_) => true,
        Datum::Range(_) | Datum::Multirange(_) => crate::adt::rangetypes::bound_values(d).into_iter().any(special),
        _ => false,
    }
}

type Pair = (Bound, Bound);

fn encode_pair(out: &mut Vec<u8>, p: Option<&Pair>, descs: &mut Vec<RowDesc>) {
    out.push(crate::adt::rangetypes::flags(p));
    for b in p.iter().flat_map(|(l, u)| [&l.val, &u.val]).flatten() {
        encode(out, b, descs);
    }
}

fn decode_pair(r: &mut Reader, descs: &[RowDesc]) -> Option<Option<Pair>> {
    let f = r.u8()?;
    if f & 0x01 != 0 {
        return Some(None);
    }
    let mut bound = |inc: u8, inf: u8| Some(Bound { val: if f & inf != 0 { None } else { Some(decode(r, descs)?) }, inc: f & inc != 0 });
    let lower = bound(0x02, 0x08)?;
    Some(Some((lower, bound(0x04, 0x10)?)))
}

fn encode(out: &mut Vec<u8>, d: &Datum, descs: &mut Vec<RowDesc>) {
    match d {
        Datum::Reg(oid, name) => {
            out.push(T_REG);
            codec::put_u32(out, *oid);
            out.push(match name {
                RegName::Unknown => 0,
                RegName::Of(k) => k.code(),
                RegName::Shown(_) => u8::MAX,
            });
            codec::put_bytes(out, if let RegName::Shown(n) = name { n.as_bytes() } else { b"" });
        }
        Datum::Record(r) => {
            out.push(T_RECORD);
            codec::put_u32(out, r.typ);
            let desc = if r.typ == 0 { r.desc() } else { Default::default() };
            let at = descs.iter().position(|x| Arc::ptr_eq(x, &desc)).or_else(|| descs.iter().position(|x| *x == desc)).unwrap_or_else(|| {
                descs.push(desc);
                descs.len() - 1
            });
            codec::put_u32(out, at as u32);
            codec::put_u32(out, r.vals.len() as u32);
            r.vals.iter().for_each(|v| encode(out, v, descs));
        }
        Datum::Array(a) if a.items.iter().any(special) => {
            out.push(T_ARRAY);
            codec::put_u32(out, a.lower as u32);
            codec::put_u32(out, a.elem_oid);
            codec::put_dims(out, a);
            codec::put_u32(out, a.items.len() as u32);
            a.items.iter().for_each(|v| encode(out, v, descs));
        }
        Datum::Range(r) if special(d) => {
            out.push(T_RANGE);
            codec::put_u32(out, r.oid);
            encode_pair(out, r.span.as_ref(), descs);
        }
        Datum::Multirange(m) if special(d) => {
            out.push(T_MULTIRANGE);
            codec::put_u32(out, m.oid);
            codec::put_u32(out, m.ranges.len() as u32);
            m.ranges.iter().for_each(|p| encode_pair(out, Some(p), descs));
        }
        d => codec::encode_datum(out, d),
    }
}

fn decode(r: &mut Reader, descs: &[RowDesc]) -> Option<Datum> {
    let list = |r: &mut Reader| -> Option<Vec<Datum>> {
        let n = r.u32()? as usize;
        (0..n).map(|_| decode(r, descs)).collect()
    };
    Some(match r.peek()? {
        T_REG => {
            r.u8()?;
            let (oid, named) = (r.u32()?, r.u8()?);
            let name = std::str::from_utf8(r.bytes()?).ok()?;
            Datum::Reg(
                oid,
                match named {
                    0 => RegName::Unknown,
                    u8::MAX => RegName::Shown(name.into()),
                    k => RegName::Of(RegKind::of_code(k)?),
                },
            )
        }
        T_RECORD => {
            r.u8()?;
            let (typ, at) = (r.u32()?, r.u32()? as usize);
            let vals = list(r)?;
            if typ == 0 { RecordVal::datum(vals, descs.get(at)?.clone()) } else { RecordVal::of_type(vals, typ) }
        }
        T_ARRAY => {
            r.u8()?;
            let (lower, elem_oid) = (r.u32()? as i32, r.u32()?);
            let (vector, dims) = codec::get_dims(r)?;
            Datum::Array(Arc::new(ArrayVal { lower, elem_oid, vector, items: list(r)?, dims }))
        }
        T_RANGE => {
            r.u8()?;
            let oid = r.u32()?;
            crate::adt::rangetypes::range(oid, decode_pair(r, descs)?)
        }
        T_MULTIRANGE => {
            r.u8()?;
            let (oid, n) = (r.u32()?, r.u32()?);
            let ranges = (0..n).map(|_| decode_pair(r, descs)?).collect::<Option<Vec<_>>>()?;
            Datum::Multirange(Arc::new(MultirangeVal { oid, ranges }))
        }
        _ => codec::decode_datum(r)?,
    })
}

/// A row: how many values, and these. (Rows of joins have many columns that
/// nobody reads)
fn put_row<'d>(out: &mut Vec<u8>, row: impl ExactSizeIterator<Item = &'d Datum>, descs: &mut Vec<RowDesc>) {
    fn flush(out: &mut Vec<u8>, nulls: &mut u8) {
        match *nulls {
            n @ 0..3 => (0..n).for_each(|_| codec::encode_datum(out, &Datum::Null)),
            n => out.extend_from_slice(&[T_NULLS, n]),
        }
        *nulls = 0;
    }
    codec::put_u32(out, row.len() as u32);
    let mut nulls = 0u8;
    for d in row {
        if matches!(d, Datum::Null) {
            nulls += 1;
            if nulls == u8::MAX {
                flush(out, &mut nulls);
            }
            continue;
        }
        flush(out, &mut nulls);
        encode(out, d, descs);
    }
    flush(out, &mut nulls);
}

/// The row; `slim`: that has only some columns of it
fn get_row(r: &mut Reader, descs: &[RowDesc], slim: Option<&Narrow>) -> Option<Row> {
    let len = r.u32()? as usize;
    let columns = slim.and_then(|s| s.columns.as_ref());
    let width = if columns.is_some() { slim?.width } else { len };
    let mut row = Vec::with_capacity(width);
    let mut n = 0;
    while n < len {
        if r.peek() == Some(T_NULLS) {
            r.u8();
            n += (r.u8()? as usize).max(1);
            continue;
        }
        row.resize(columns.map_or(Some(n), |c| c.get(n).copied())?, Datum::Null);
        row.push(decode(r, descs)?);
        n += 1;
    }
    row.resize(width, Datum::Null);
    Some(row)
}

/// A sequence of rows in a temporary file
pub struct RowFile {
    file: TempFile,
    descs: Vec<RowDesc>,
    scratch: Vec<u8>,
    rows: usize,
}

impl RowFile {
    pub fn create() -> PgResult<RowFile> {
        Ok(RowFile { file: TempFile::create()?, descs: vec![], scratch: vec![], rows: 0 })
    }

    pub fn push(&mut self, row: &[Datum]) -> PgResult<()> {
        self.scratch.clear();
        self.scratch.extend_from_slice(&[0; 4]);
        put_row(&mut self.scratch, row.iter(), &mut self.descs);
        let n = u32::try_from(self.scratch.len() - 4).map_err(|_| PgError::new("54000", "row is too large for a temporary file"))?;
        self.scratch[..4].copy_from_slice(&n.to_le_bytes());
        self.rows += 1;
        self.file.write(&self.scratch)?;
        if self.scratch.capacity() > 1 << 20 {
            self.scratch = Vec::new();
        }
        Ok(())
    }

    pub fn len(&self) -> usize {
        self.rows
    }

    /// in bytes
    pub fn size(&self) -> u64 {
        self.file.written + self.file.buf.len() as u64
    }

    /// Nothing is written after this
    pub fn finish(&mut self) -> PgResult<()> {
        self.scratch = Vec::new();
        self.file.flush()
    }
}

/// Where a reader of a file is
struct Position {
    at: u64,
    buf: Vec<u8>,
    /// what of `buf` has been read
    used: usize,
    chunk: usize,
}

impl Position {
    fn new(chunk: usize) -> Position {
        Position::from(0, chunk)
    }

    fn from(at: u64, chunk: usize) -> Position {
        Position { at, buf: Vec::new(), used: 0, chunk }
    }

    /// The next row
    fn next(&mut self, f: &RowFile) -> PgResult<Option<Row>> {
        let bad = || PgError::new("XX001", "invalid row in temporary file");
        let Some(at) = self.record(&f.file)? else { return Ok(None) };
        let mut r = Reader::new(&self.buf[at]);
        get_row(&mut r, &f.descs, None).ok_or_else(bad).map(Some)
    }

    /// Where the bytes after the next length are in the buffer, until more is
    /// read
    fn record(&mut self, f: &TempFile) -> PgResult<Option<std::ops::Range<usize>>> {
        if !self.fill(f, 4)? {
            return Ok(None);
        }
        let n = u32::from_le_bytes(self.buf[self.used..self.used + 4].try_into().expect("four bytes")) as usize;
        self.used += 4;
        if !self.fill(f, n)? && n > 0 {
            return Err(PgError::new("XX001", "invalid row in temporary file"));
        }
        self.used += n;
        Ok(Some(self.used - n..self.used))
    }

    /// Have `n` bytes in the buffer. False: the end
    fn fill(&mut self, f: &TempFile, n: usize) -> PgResult<bool> {
        let have = self.buf.len() - self.used;
        if have >= n {
            return Ok(true);
        }
        let left = f.written - self.at;
        if have == 0 && left == 0 {
            return Ok(false);
        }
        self.buf.drain(..self.used);
        self.used = 0;
        let more = (n - have).max(self.chunk).min(left as usize);
        self.buf.resize(have + more, 0);
        f.read_at(&mut self.buf[have..], self.at)?;
        self.at += more as u64;
        if self.buf.len() < n {
            return Err(PgError::new("XX001", "invalid row in temporary file"));
        }
        crate::interrupt::check_for_interrupts()?;
        Ok(true)
    }
}

/// Reads a file from its start
pub struct RowReader {
    file: Rc<RowFile>,
    position: Position,
}

impl RowReader {
    pub fn new(mut f: RowFile) -> PgResult<RowReader> {
        f.finish()?;
        Ok(RowReader { file: Rc::new(f), position: Position::new(BUFFER) })
    }

    pub fn next(&mut self) -> PgResult<Option<Row>> {
        self.position.next(&self.file)
    }
}

// ----------------------------------------------------------------------
// Sizes
// ----------------------------------------------------------------------

/// How long a row is as a MinimalTuple (heap_form_minimal_tuple())
pub fn tuple_len(row: &[Datum]) -> usize {
    tuple_len_of(row.iter())
}

fn tuple_len_of<'d>(row: impl ExactSizeIterator<Item = &'d Datum>) -> usize {
    let width = row.len();
    let (mut at, mut nulls) = (0usize, false);
    for d in row {
        let (size, align) = match d {
            Datum::Null => {
                nulls = true;
                continue;
            }
            Datum::Bool(_) => (1, 1),
            Datum::Int2(_) => (2, 2),
            Datum::Int4(_) | Datum::Float4(_) | Datum::Date(_) | Datum::Oid(_) | Datum::Reg(..) | Datum::Enum(..) => (4, 4),
            Datum::Int8(_) | Datum::Float8(_) | Datum::Time(_) | Datum::Timestamp(_) | Datum::TimestampTz(_) => (8, 8),
            Datum::Interval(_) => (16, 8),
            Datum::Geo(g) => (crate::adt::geo::size(g), 8),
            Datum::Basic(b) if crate::adt::basic::size(b).1.is_some() => (crate::adt::basic::size(b).0, crate::adt::basic::size(b).1.unwrap_or(1)),
            d => {
                let n = match d {
                    Datum::Text(s) => s.len(),
                    Datum::Bytea(b) => b.len(),
                    Datum::TsVector(v) => v.size() - 4,
                    Datum::TsQuery(q) => q.size() - 4,
                    Datum::Bit(b) => b.bytes.len() + 4,
                    Datum::Basic(b) => crate::adt::basic::size(b).0,
                    // (its digits, four in two bytes)
                    Datum::Numeric(n) => 2 + n.text_len().div_ceil(4) * 2,
                    Datum::Record(r) => 20 + tuple_len(&r.vals),
                    Datum::Array(a) => 20 + a.items.iter().map(|x| tuple_len(std::slice::from_ref(x)) - 16).sum::<usize>(),
                    d => codec::encoded_len(std::slice::from_ref(d)),
                };
                if n < 126 { (n + 1, 1) } else { (n + 4, 4) }
            }
        };
        at = at.next_multiple_of(align) + size;
    }
    let header = 15 + if nulls { width.div_ceil(8) } else { 0 };
    header.next_multiple_of(8) + at
}

// ----------------------------------------------------------------------
// tuplestore.c
// ----------------------------------------------------------------------

/// Rows that are read more than once, in the order they came
pub struct Store {
    limit: usize,
    bytes: usize,
    rows: Vec<Row>,
    file: Option<RowFile>,
    /// where every BLOCK-th row starts in the file
    marks: Vec<u64>,
    /// the blocks that were read last, for get(): their numbers, rows, and
    /// when they were used
    blocks: Vec<(usize, Vec<Row>, u64)>,
    clock: u64,
}

impl std::fmt::Debug for Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Store({} rows)", self.len())
    }
}

const BLOCK: usize = 64;
const BLOCKS: usize = 8;

/// The rows of a result that is too large for the memory, on their way to
/// the client
#[derive(Clone)]
pub struct Stored(pub Arc<Mutex<Store>>);

impl std::fmt::Debug for Stored {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Stored")
    }
}

impl PartialEq for Stored {
    fn eq(&self, o: &Stored) -> bool {
        Arc::ptr_eq(&self.0, &o.0)
    }
}

impl Store {
    pub fn new(limit: f64) -> Store {
        Store { limit: limit as usize, bytes: 0, rows: vec![], file: None, marks: vec![], blocks: vec![], clock: 0 }
    }

    /// Rows that are in memory already stay there
    pub fn of(rows: Vec<Row>) -> Store {
        Store { rows, ..Store::new(f64::INFINITY) }
    }

    /// The rows, if they are in memory
    pub fn into_rows(self) -> Result<Vec<Row>, Store> {
        if self.file.is_some() { Err(self) } else { Ok(self.rows) }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Any row, by its number
    #[inline]
    pub fn get(&mut self, i: usize) -> PgResult<&Row> {
        if self.file.is_none() {
            return Ok(&self.rows[i]);
        }
        let k = self.block(i / BLOCK)?;
        Ok(&self.blocks[k].1[i % BLOCK])
    }

    fn block(&mut self, n: usize) -> PgResult<usize> {
        self.clock += 1;
        if let Some(k) = self.blocks.iter().position(|b| b.0 == n) {
            self.blocks[k].2 = self.clock;
            return Ok(k);
        }
        let f = self.file.as_mut().expect("it has a file");
        f.finish()?;
        let end = self.marks.get(n + 1).copied().unwrap_or(f.file.written);
        let mut p = Position::from(self.marks[n], (end - self.marks[n]) as usize);
        let mut rows = Vec::with_capacity(BLOCK);
        while rows.len() < BLOCK
            && let Some(r) = p.next(f)?
        {
            rows.push(r);
        }
        let k = if self.blocks.len() < BLOCKS {
            self.blocks.push((0, vec![], 0));
            self.blocks.len() - 1
        } else {
            (0..BLOCKS).min_by_key(|k| self.blocks[*k].2).expect("there are some")
        };
        self.blocks[k] = (n, rows, self.clock);
        Ok(k)
    }

    /// The first `n` values of a row, which nobody asks for again
    pub fn take(&mut self, i: usize, n: usize) -> PgResult<Row> {
        if self.file.is_none() {
            return Ok(self.rows[i][..n].iter_mut().map(|d| std::mem::replace(d, Datum::Null)).collect());
        }
        Ok(self.get(i)?[..n].to_vec())
    }

    fn write(f: &mut RowFile, marks: &mut Vec<u64>, row: &Row) -> PgResult<()> {
        if f.len() % BLOCK == 0 {
            marks.push(f.size());
        }
        f.push(row)
    }

    pub fn push(&mut self, row: Row) -> PgResult<()> {
        if let Some(f) = &mut self.file {
            // (the last block grows)
            if f.len() % BLOCK != 0 {
                let last = f.len() / BLOCK;
                self.blocks.retain(|b| b.0 != last);
            }
            return Store::write(f, &mut self.marks, &row);
        }
        self.bytes += tuple_len(&row) + 16;
        self.rows.push(row);
        if self.bytes > self.limit {
            // dumptuples()
            let mut f = RowFile::create()?;
            for r in std::mem::take(&mut self.rows) {
                Store::write(&mut f, &mut self.marks, &r)?;
            }
            self.file = Some(f);
        }
        Ok(())
    }

    pub fn len(&self) -> usize {
        self.file.as_ref().map_or(self.rows.len(), RowFile::len)
    }

    /// All rows, with their numbers, until `f` says that it is enough
    pub fn each(&mut self, f: &mut dyn FnMut(usize, &Row) -> PgResult<bool>) -> PgResult<bool> {
        let Some(file) = &mut self.file else {
            for (i, r) in self.rows.iter().enumerate() {
                if !f(i, r)? {
                    return Ok(false);
                }
            }
            return Ok(true);
        };
        file.finish()?;
        let (mut p, mut i) = (Position::new(BUFFER), 0);
        while let Some(r) = p.next(file)? {
            if !f(i, &r)? {
                return Ok(false);
            }
            i += 1;
        }
        Ok(true)
    }

    /// To take the rows out one by one
    pub fn into_reader(self) -> PgResult<StoreReader> {
        Ok(match self.file {
            Some(f) => StoreReader::File(RowReader::new(f)?),
            None => StoreReader::Memory(self.rows.into_iter()),
        })
    }
}

pub enum StoreReader {
    Memory(std::vec::IntoIter<Row>),
    File(RowReader),
}

impl StoreReader {
    pub fn next(&mut self) -> PgResult<Option<Row>> {
        match self {
            StoreReader::Memory(r) => Ok(r.next()),
            StoreReader::File(r) => r.next(),
        }
    }
}

// ----------------------------------------------------------------------
// tuplesort.c
// ----------------------------------------------------------------------

/// A column to sort by
#[derive(Debug, Clone, Copy)]
pub struct SortColumn {
    pub column: usize,
    pub desc: bool,
    pub nulls_first: bool,
}

/// Rows without the columns that nobody reads, as long as they are kept
pub struct Narrow {
    /// where those are that are left (None: all of them)
    columns: Option<Vec<usize>>,
    width: usize,
}

impl Narrow {
    /// Of rows of `width` columns: `keep`, if that is known, and `also`
    pub fn new(width: usize, keep: Option<&[usize]>, also: impl Iterator<Item = usize>) -> Narrow {
        let columns = keep.map(|k| {
            let mut v: Vec<usize> = k.iter().copied().filter(|c| *c < width).chain(also).collect();
            v.sort_unstable();
            v.dedup();
            v
        });
        // (it has to be worth it)
        Narrow { columns: columns.filter(|c| c.len() + 2 < width), width }
    }

    /// Where a column is in such a row
    pub fn place(&self, column: usize) -> usize {
        self.columns.as_ref().map_or(column, |c| c.binary_search(&column).expect("a column that is kept"))
    }

    pub fn len(&self) -> usize {
        self.columns.as_ref().map_or(self.width, Vec::len)
    }

    pub fn pack(&self, mut row: Row) -> Row {
        match &self.columns {
            Some(c) => c.iter().map(|c| std::mem::replace(&mut row[*c], Datum::Null)).collect(),
            None => row,
        }
    }

    /// The row as it was, with NULLs for the others
    pub fn unpack(&self, row: Row) -> Row {
        let Some(c) = &self.columns else { return row };
        let mut out = Vec::with_capacity(self.width);
        for (c, d) in c.iter().zip(row) {
            out.resize(*c, Datum::Null);
            out.push(d);
        }
        out.resize(self.width, Datum::Null);
        out
    }
}

/// Rows to sort: in memory as long as they fit, else in sorted runs on disk
/// that are merged. Equal rows stay in the order they came
///
/// After the first run the rows are kept as bytes, as the runs have them: a
/// key whose bytes are in the order that is wanted, and the values. So they
/// are compared and merged without being read
pub struct RowSort {
    by: Vec<SortColumn>,
    slim: Narrow,
    limit: usize,
    /// only so many rows are wanted
    bound: Option<usize>,
    /// with the start of the first key: see [`start`]
    rows: Vec<(u64, Row)>,
    /// the same as bytes: the start of the key, and where the row is
    index: Vec<(u64, usize)>,
    arena: Vec<u8>,
    descs: Vec<RowDesc>,
    /// what kinds of values the keys have (0: none yet), and are all of them
    /// of those that there are keys for?
    kinds: Vec<u8>,
    keyed: bool,
    /// as tuplesort.c counts them, without the array of them
    bytes: usize,
    /// the same on its tapes
    left: u64,
    runs: Vec<TempFile>,
    /// what the runs would take on PostgreSQL's tapes
    tape: u64,
}

/// What a sorted row goes to
type Out<'s> = dyn FnMut(Row) -> PgResult<bool> + 's;

fn compare(by: &[SortColumn], a: &Row, b: &Row) -> Ordering {
    by.iter().map(|k| sort_cmp(&a[k.column], &b[k.column], k.desc, k.nulls_first)).find(|c| *c != Ordering::Equal).unwrap_or(Ordering::Equal)
}

/// The start of a key as a number that is in the same order, so that most
/// comparisons need not look at the rows (SortTuple.datum1 and the
/// abbreviated keys of tuplesort.c). Equal ones say nothing
fn start(by: &[SortColumn], row: &Row) -> u64 {
    let Some(k) = by.first() else { return 0 };
    let number = |v: f64| {
        let bits = (if v.is_nan() { f64::NAN.abs() } else { v + 0.0 }).to_bits();
        if bits >> 63 == 0 { bits | 1 << 63 } else { !bits }
    };
    let n = match &row[k.column] {
        Datum::Null => return if k.nulls_first { 0 } else { u64::MAX },
        Datum::Bool(b) => u64::from(*b),
        Datum::Int2(v) => i64::from(*v) as u64 ^ 1 << 63,
        Datum::Int4(v) | Datum::Date(v) => i64::from(*v) as u64 ^ 1 << 63,
        Datum::Int8(v) | Datum::Time(v) | Datum::Timestamp(v) | Datum::TimestampTz(v) => *v as u64 ^ 1 << 63,
        Datum::Float4(v) => number(f64::from(*v)),
        Datum::Float8(v) => number(*v),
        Datum::Numeric(n) => number(n.to_f64()),
        Datum::Oid(o) | Datum::Reg(o, _) => u64::from(*o),
        Datum::Enum(_, place) => number(*place),
        Datum::Text(s) => first_bytes(s.as_bytes()),
        Datum::Bytea(b) => first_bytes(b),
        // (nothing is known of the others)
        _ => 1 << 63,
    };
    if k.desc { !n } else { n }
}

/// The key of one column: bytes in the order that is wanted. False: there is
/// none for this value, or it is of another kind than those before
fn put_key(out: &mut Vec<u8>, d: &Datum, k: &SortColumn, kind: &mut u8) -> bool {
    if matches!(d, Datum::Null) {
        out.push(if k.nulls_first { 0 } else { 2 });
        return true;
    }
    out.push(1);
    let at = out.len();
    let int = |v: i32| (v as u32 ^ 1 << 31).to_be_bytes();
    let long = |v: i64| (v as u64 ^ 1 << 63).to_be_bytes();
    let number = |v: f64| {
        let bits = (if v.is_nan() { f64::NAN.abs() } else { v + 0.0 }).to_bits();
        (if bits >> 63 == 0 { bits | 1 << 63 } else { !bits }).to_be_bytes()
    };
    // (the end is before all other bytes)
    let text = |out: &mut Vec<u8>, b: &[u8]| {
        let mut rest = b;
        while let Some(n) = rest.iter().position(|b| *b == 0) {
            out.extend_from_slice(&rest[..n]);
            out.extend_from_slice(&[0, 1]);
            rest = &rest[n + 1..];
        }
        out.extend_from_slice(rest);
        out.extend_from_slice(&[0, 0]);
    };
    let own = match d {
        Datum::Bool(b) => {
            out.push(u8::from(*b));
            1
        }
        Datum::Int2(v) => {
            out.extend_from_slice(&int(i32::from(*v)));
            2
        }
        Datum::Int4(v) => {
            out.extend_from_slice(&int(*v));
            2
        }
        Datum::Int8(v) => {
            out.extend_from_slice(&long(*v));
            3
        }
        Datum::Float4(v) => {
            out.extend_from_slice(&number(f64::from(*v)));
            4
        }
        Datum::Float8(v) => {
            out.extend_from_slice(&number(*v));
            4
        }
        Datum::Numeric(n) => {
            n.sort_key(out);
            5
        }
        Datum::Text(s) => {
            text(out, s.as_bytes());
            6
        }
        Datum::Bytea(b) => {
            text(out, b);
            7
        }
        Datum::Date(v) => {
            out.extend_from_slice(&int(*v));
            8
        }
        Datum::Time(v) | Datum::Timestamp(v) | Datum::TimestampTz(v) => {
            out.extend_from_slice(&long(*v));
            9
        }
        Datum::Oid(o) | Datum::Reg(o, _) => {
            out.extend_from_slice(&o.to_be_bytes());
            10
        }
        _ => return false,
    };
    if k.desc {
        out[at..].iter_mut().for_each(|b| *b = !*b);
    }
    let before = std::mem::replace(kind, own);
    before == 0 || before == own
}

/// Tell the processor that the row in this place will be read soon
#[inline]
fn ahead(rows: &[(u64, Row)], place: usize) {
    #[cfg(target_arch = "x86_64")]
    {
        use std::arch::x86_64::{_MM_HINT_T0, _mm_prefetch};
        if let Some((_, r)) = rows.get(place) {
            // SAFETY: this only is a hint, for any address
            unsafe { _mm_prefetch::<_MM_HINT_T0>(r.as_ptr().cast()) };
        }
        for d in rows.get(place / 2).iter().flat_map(|r| &r.1) {
            if let Datum::Text(s) = d {
                // SAFETY: the same
                unsafe { _mm_prefetch::<_MM_HINT_T0>(s.as_ptr().cast()) };
            }
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = (rows, place);
}

fn first_bytes(b: &[u8]) -> u64 {
    match b.first_chunk::<8>() {
        Some(f) => u64::from_be_bytes(*f),
        None => {
            let mut f = [0; 8];
            f[..b.len()].copy_from_slice(b);
            u64::from_be_bytes(f)
        }
    }
}

/// What a tuple takes in memory: one that may be freed before the end has a
/// header, and a size that is a power of two (palloc())
pub fn sorted_len(row: &[Datum], bounded: bool) -> usize {
    chunk_len(tuple_len(row), bounded)
}

fn chunk_len(n: usize, bounded: bool) -> usize {
    if bounded { n.next_power_of_two() + 8 } else { n.next_multiple_of(8) }
}

/// (the length, the length of the key, the key, the values)
fn key_of(record: &[u8]) -> &[u8] {
    let n = record.first_chunk::<4>().map_or(0, |n| u32::from_le_bytes(*n) as usize);
    &record[4..4 + n]
}

impl RowSort {
    pub fn new(by: Vec<SortColumn>, work_mem: f64, bound: Option<usize>) -> RowSort {
        let kinds = vec![0; by.len()];
        let slim = Narrow { columns: None, width: 0 };
        RowSort { by, slim, limit: work_mem as usize, bound, rows: vec![], index: vec![], arena: vec![], descs: vec![], kinds, keyed: true, bytes: 0, left: 0, runs: vec![], tape: 0 }
    }

    /// Of rows of which only some columns are read. The columns to sort by
    /// are those of the whole rows
    pub fn narrow(by: Vec<SortColumn>, work_mem: f64, bound: Option<usize>, slim: Narrow) -> RowSort {
        RowSort { slim, ..RowSort::new(by, work_mem, bound) }
    }

    /// The bytes of a row, after those of the others
    fn put(&mut self, row: &Row) -> PgResult<()> {
        let at = self.arena.len();
        self.arena.extend_from_slice(&[0; 8]);
        if self.keyed {
            for (k, kind) in self.by.iter().zip(&mut self.kinds) {
                if !put_key(&mut self.arena, &row[k.column], k, kind) {
                    self.keyed = false;
                    break;
                }
            }
        }
        let key = self.arena.len() - at - 8;
        match &self.slim.columns {
            Some(c) => put_row(&mut self.arena, c.iter().map(|c| &row[*c]), &mut self.descs),
            None => put_row(&mut self.arena, row.iter(), &mut self.descs),
        }
        let n = u32::try_from(self.arena.len() - at - 4).map_err(|_| PgError::new("54000", "row is too large for a temporary file"))?;
        self.arena[at..at + 4].copy_from_slice(&n.to_le_bytes());
        self.arena[at + 4..at + 8].copy_from_slice(&(key as u32).to_le_bytes());
        self.index.push((first_bytes(&self.arena[at + 8..at + 8 + key]), at));
        Ok(())
    }

    fn record(&self, at: usize) -> &[u8] {
        let n = u32::from_le_bytes(self.arena[at..at + 4].try_into().expect("four bytes")) as usize;
        &self.arena[at + 4..at + 4 + n]
    }

    /// The row that these bytes are
    fn row(&self, record: &[u8]) -> PgResult<Row> {
        let mut r = Reader::new(record);
        r.pos = 4 + key_of(record).len();
        get_row(&mut r, &self.descs, Some(&self.slim)).ok_or_else(|| PgError::new("XX001", "invalid row in temporary file"))
    }

    pub fn push(&mut self, row: Row) -> PgResult<()> {
        let n = match &self.slim.columns {
            Some(c) => tuple_len_of(c.iter().map(|c| &row[*c])),
            None => tuple_len(&row),
        };
        self.bytes += chunk_len(n, self.bound.is_some());
        self.left += n as u64 - 6;
        if self.runs.is_empty() {
            let first = start(&self.by, &row);
            self.rows.push((first, self.slim.pack(row)));
        } else {
            self.put(&row)?;
        }
        // (the rows that LIMIT cannot reach need not be kept)
        if let Some(n) = self.bound
            && self.rows.len() >= n.saturating_mul(2).max(1000)
        {
            self.sort();
            self.rows.truncate(n);
            self.bytes = self.rows.iter().map(|r| sorted_len(&r.1, true)).sum();
            self.left = self.rows.iter().map(|r| tuple_len(&r.1) as u64 - 6).sum();
        }
        if self.bytes + 24 * (self.rows.len() + self.index.len()).max(1024) > self.limit {
            self.dump()?;
        }
        Ok(())
    }

    fn sort(&mut self) {
        let by: Vec<SortColumn> = self.by.iter().map(|k| SortColumn { column: self.slim.place(k.column), ..*k }).collect();
        self.rows.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| compare(&by, &a.1, &b.1)));
    }

    /// dumptuples(): a run of what is in memory
    fn dump(&mut self) -> PgResult<()> {
        let mut f = TempFile::create()?;
        if !self.rows.is_empty() {
            self.sort();
            if let Some(n) = self.bound {
                self.rows.truncate(n);
            }
            for (_, r) in std::mem::take(&mut self.rows) {
                self.arena.clear();
                self.put(&self.slim.unpack(r))?;
                f.write(&self.arena)?;
            }
        } else {
            let mut index = std::mem::take(&mut self.index);
            if self.keyed {
                index.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| key_of(self.record(a.1)).cmp(key_of(self.record(b.1)))).then(a.1.cmp(&b.1)));
            } else {
                let mut rows = index.iter().map(|x| Ok((self.row(self.record(x.1))?, x.1))).collect::<PgResult<Vec<_>>>()?;
                rows.sort_by(|a, b| compare(&self.by, &a.0, &b.0));
                index = rows.into_iter().map(|r| (0, r.1)).collect();
            }
            if let Some(n) = self.bound {
                index.truncate(n);
            }
            for (_, at) in index {
                f.write(&self.arena[at..at + 4 + self.record(at).len()])?;
            }
        }
        f.flush()?;
        self.arena.clear();
        self.index.clear();
        self.tape += self.left;
        (self.bytes, self.left) = (0, 0);
        self.runs.push(f);
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty() && self.runs.is_empty()
    }

    /// kB on disk, if it needed any
    pub fn disk(&self) -> Option<u64> {
        // (blocks with a trailer, the last ones of a few tapes not full)
        (!self.runs.is_empty()).then(|| ((self.tape + self.left).div_ceil(8176) + 2) * 8)
    }

    /// tuplesort_performsort() and the reading of all rows. The sort can be
    /// used again then
    pub fn finish(&mut self, out: &mut Out) -> PgResult<bool> {
        if self.runs.is_empty() {
            self.sort();
            (self.bytes, self.left) = (0, 0);
            let mut rows = std::mem::take(&mut self.rows).into_iter();
            while let Some((_, r)) = rows.next() {
                // (sorted rows are all over the memory)
                ahead(rows.as_slice(), 12);
                if !out(self.slim.unpack(r))? {
                    return Ok(false);
                }
            }
            return Ok(true);
        }
        if !self.index.is_empty() {
            self.dump()?;
        }
        (self.arena, self.index) = (vec![], vec![]);
        // tuplesort_merge_order(): so many runs at a time, neighbors first
        let order = (self.limit / CHUNK).clamp(6, 500);
        while self.runs.len() > order {
            let mut runs = std::mem::take(&mut self.runs).into_iter();
            loop {
                let some: Vec<TempFile> = runs.by_ref().take(order).collect();
                if some.is_empty() {
                    break;
                }
                let mut f = TempFile::create()?;
                self.merge(some, &mut |r| {
                    f.write(&(r.len() as u32).to_le_bytes())?;
                    f.write(r)?;
                    Ok(true)
                })?;
                f.flush()?;
                self.runs.push(f);
            }
        }
        self.tape = 0;
        let runs = std::mem::take(&mut self.runs);
        let more = self.merge(runs, &mut |r| out(self.row(r)?))?;
        self.descs.clear();
        self.kinds.fill(0);
        self.keyed = true;
        Ok(more)
    }

    /// mergeonerun(). What `out` gets are the bytes of the rows
    fn merge(&self, runs: Vec<TempFile>, out: &mut dyn FnMut(&[u8]) -> PgResult<bool>) -> PgResult<bool> {
        /// The next row of a run
        struct Next {
            input: Position,
            at: std::ops::Range<usize>,
            /// if there are no keys
            row: Row,
        }
        impl Next {
            fn record(&self) -> &[u8] {
                &self.input.buf[self.at.clone()]
            }
        }
        let chunk = (BUFFER * 8 / runs.len().max(1)).clamp(CHUNK, BUFFER);
        let mut next: Vec<Next> = runs.iter().map(|_| Next { input: Position::new(chunk), at: 0..0, row: vec![] }).collect();
        // the start of the next key of a run; None: it is at its end
        let step = |n: &mut Next, f: &TempFile| -> PgResult<Option<u64>> {
            let Some(at) = n.input.record(f)? else { return Ok(None) };
            n.at = at;
            if !self.keyed {
                n.row = self.row(n.record())?;
                return Ok(Some(0));
            }
            Ok(Some(first_bytes(key_of(n.record()))))
        };
        // a heap of the runs
        type Head = (u64, usize);
        let less = |next: &[Next], a: Head, b: Head| {
            let (x, y) = (&next[a.1], &next[b.1]);
            let rest = || if self.keyed { key_of(x.record()).cmp(key_of(y.record())) } else { compare(&self.by, &x.row, &y.row) };
            a.0.cmp(&b.0).then_with(rest).then(a.1.cmp(&b.1)) == Ordering::Less
        };
        let down = |next: &[Next], heap: &mut [Head], mut i: usize| loop {
            let mut least = i;
            for c in [2 * i + 1, 2 * i + 2] {
                if c < heap.len() && less(next, heap[c], heap[least]) {
                    least = c;
                }
            }
            if least == i {
                return;
            }
            heap.swap(i, least);
            i = least;
        };
        let mut heap: Vec<Head> = Vec::with_capacity(runs.len());
        for (i, f) in runs.iter().enumerate() {
            if let Some(k) = step(&mut next[i], f)? {
                heap.push((k, i));
            }
        }
        for i in (0..heap.len() / 2).rev() {
            down(&next, &mut heap, i);
        }
        while let Some(&(_, i)) = heap.first() {
            if !out(next[i].record())? {
                return Ok(false);
            }
            match step(&mut next[i], &runs[i])? {
                Some(k) => heap[0] = (k, i),
                None => {
                    heap.swap_remove(0);
                }
            }
            if !heap.is_empty() {
                down(&next, &mut heap, 0);
            }
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(n: usize) -> Vec<Row> {
        (0..n).map(|i| vec![Datum::Int4((i * 7919 % 1009) as i32), if i % 5 == 0 { Datum::Null } else { Datum::Text(format!("t{}", i % 13)) }, Datum::Int8(i as i64)]).collect()
    }

    /// the same order from memory, from a few runs, and from merges of merges
    #[test]
    fn narrow_rows() {
        let row: Row = (0..9).map(Datum::Int4).collect();
        let n = Narrow::new(9, Some(&[2, 5]), [7, 2].into_iter());
        assert_eq!((n.len(), n.place(5), n.place(7)), (3, 1, 2));
        let small = n.pack(row.clone());
        assert_eq!(small, vec![Datum::Int4(2), Datum::Int4(5), Datum::Int4(7)]);
        let back = n.unpack(small);
        assert!(back.iter().enumerate().all(|(i, d)| *d == if [2, 5, 7].contains(&i) { Datum::Int4(i as i32) } else { Datum::Null }));
        assert_eq!(back.len(), 9);
        let n = Narrow::new(9, None, [].into_iter());
        assert_eq!(n.unpack(n.pack(row.clone())), row);
        // runs of NULLs in a file
        let mut f = RowFile::create().unwrap();
        let mut wide = vec![Datum::Null; 600];
        (wide[3], wide[300], wide[302]) = (Datum::Int4(3), Datum::Text("x".into()), Datum::Bool(true));
        for r in [&wide, &back, &row, &vec![]] {
            f.push(r).unwrap();
        }
        assert!(f.size() < 200);
        let mut r = RowReader::new(f).unwrap();
        for want in [&wide, &back, &row, &vec![]] {
            assert_eq!(r.next().unwrap().as_ref(), Some(want));
        }
        assert!(r.next().unwrap().is_none());
    }

    #[test]
    fn external_sorts() {
        let by = vec![SortColumn { column: 1, desc: true, nulls_first: true }, SortColumn { column: 0, desc: false, nulls_first: false }];
        let sort = |mem: f64, bound: Option<usize>| {
            let mut s = RowSort::new(by.clone(), mem, bound);
            rows(20000).into_iter().for_each(|r| s.push(r).unwrap());
            let runs = s.runs.len();
            let mut out = Vec::new();
            s.finish(&mut |r| {
                out.push(r);
                Ok(true)
            })
            .unwrap();
            (out, runs)
        };
        let (all, none) = sort(1e9, None);
        assert_eq!((all.len(), none), (20000, 0));
        let (some, runs) = sort(300000.0, None);
        assert!(runs > 1 && some == all);
        let (many, runs) = sort(28000.0, None);
        assert!(runs > 40 && many == all);
        // of rows with some columns, and by keys that have no bytes in order
        let mut s = RowSort::narrow(by.clone(), 28000.0, None, Narrow::new(12, Some(&[2]), [0, 1].into_iter()));
        let wide = |r: Row| r.into_iter().chain((0..9).map(|_| Datum::Bool(true))).collect::<Row>();
        rows(20000).into_iter().for_each(|r| s.push(wide(r)).unwrap());
        let mut i = 0;
        s.finish(&mut |r| {
            assert!(r.len() == 12 && r[..3] == all[i] && r[3..].iter().all(Datum::is_null));
            i += 1;
            Ok(true)
        })
        .unwrap();
        assert_eq!(i, 20000);
        for late in [0, 15000] {
            let mut s = RowSort::new(by.clone(), 28000.0, None);
            let value = |i: usize, d: &Datum| match d {
                Datum::Text(t) if i >= late => Datum::TimeTz(t.len() as i64 * 1000 + t.as_bytes()[1..].iter().fold(0, |a, b| a * 10 + i64::from(*b)), 0),
                _ => Datum::Null,
            };
            let all: Vec<Row> = rows(20000).into_iter().enumerate().map(|(i, r)| vec![r[0].clone(), value(i, &r[1]), r[2].clone()]).collect();
            all.iter().for_each(|r| s.push(r.clone()).unwrap());
            let mut want = all;
            want.sort_by(|a, b| compare(&by, a, b));
            let mut got = Vec::new();
            s.finish(&mut |r| {
                got.push(r);
                Ok(true)
            })
            .unwrap();
            assert!(got == want);
        }
        for mem in [1e9, 40000.0] {
            assert_eq!(sort(mem, Some(1500)).0[..1500], all[..1500]);
        }
        assert_eq!(USED.with(|u| u.borrow().load(Atomic::Relaxed)), 0);
    }

    #[test]
    fn keys_are_in_order() {
        let text = |s: &str| Datum::Text(s.into());
        let num = |s: &str| Datum::Numeric(crate::numeric::Numeric::parse(s).unwrap());
        let nan = Datum::Float8(f64::NAN);
        let lists: Vec<Vec<Datum>> = vec![
            [i32::MIN, -70000, -1, 0, 1, 300, i32::MAX].map(Datum::Int4).into(),
            [i64::MIN, -1, 0, 255, 256, i64::MAX].map(Datum::Int8).into(),
            ["", "\u{0}", "\u{0}\u{0}", "\u{0}a", "\u{1}", "a", "a\u{0}", "a\u{0}b", "a\u{1}", "ab", "abcdefghi", "abcdefghj", "é"].map(text).into(),
            [vec![f64::NEG_INFINITY, -2.5, -0.0, 1e-300, 2.5, f64::INFINITY].into_iter().map(Datum::Float8).collect(), vec![nan]].concat(),
            ["-Infinity", "-123456789012345678901.5", "-1000000000", "-999999999.9", "-1.5", "-1.05", "-0.000000001", "-0.0000000001", "0", "0.0000000001", "0.05", "0.5", "0.50000000001", "1", "1.000000001", "9", "10", "999999999", "1000000000", "1000000001", "1000000000000000000", "Infinity", "NaN"].map(num).into(),
            [false, true].map(Datum::Bool).into(),
        ];
        for (desc, nulls_first) in [(false, false), (false, true), (true, false), (true, true)] {
            let k = SortColumn { column: 0, desc, nulls_first };
            for l in &lists {
                for a in l.iter().chain([&Datum::Null]) {
                    for b in l.iter().chain([&Datum::Null]) {
                        let key = |d: &Datum| {
                            let mut v = Vec::new();
                            assert!(put_key(&mut v, d, &k, &mut 0));
                            // (what comes after it does not matter)
                            v
                        };
                        let (mut x, mut y) = (key(a), key(b));
                        assert_eq!(x.cmp(&y), sort_cmp(a, b, desc, nulls_first), "{a:?} {b:?} {desc}");
                        if x != y {
                            let c = x.cmp(&y);
                            x.push(255);
                            y.push(0);
                            assert_eq!(x.cmp(&y), c, "{a:?} {b:?}");
                        }
                    }
                }
            }
        }
        // equal, however they are written
        for (a, b) in [("1.0", "1.000"), ("0", "0.00"), ("1000000000.0", "1000000000"), ("-0.10", "-0.1")] {
            let key = |s: &str| {
                let mut v = Vec::new();
                crate::numeric::Numeric::parse(s).unwrap().sort_key(&mut v);
                v
            };
            assert_eq!(key(a), key(b));
        }
    }

    #[test]
    fn values_come_back() {
        let desc: RowDesc = Arc::new(vec![("f1".into(), crate::types::DataType::Int4)]);
        let record = RecordVal::datum(vec![Datum::Reg(1259, RegName::Shown("pg_class".into()))], desc);
        let array = Datum::Array(Arc::new(ArrayVal { lower: 1, elem_oid: 2249, vector: false, items: vec![record.clone(), Datum::Null], dims: Some([(2, 5), (1, -1)].into()) }));
        let bound = |v: Datum| Bound { val: Some(v), inc: true };
        let ends = || (bound(Datum::Reg(7, RegName::Shown("a".into()))), Bound { val: None, inc: false });
        let range = crate::adt::rangetypes::range(20000, Some(ends()));
        let plain = crate::adt::rangetypes::range(3904, None);
        let multirange = Datum::Multirange(Arc::new(MultirangeVal { oid: 20001, ranges: vec![ends(), (bound(record.clone()), bound(record.clone()))] }));
        let row = vec![range, plain, multirange, Datum::Reg(7, RegName::Of(RegKind::Type)), record, array, Datum::Float8(-0.0), Datum::Bytea(Arc::new(vec![0; 200000]))];
        let mut s = Store::new(100.0);
        for _ in 0..3 {
            s.push(row.clone()).unwrap();
        }
        let mut n = 0;
        s.each(&mut |i, r| {
            assert_eq!((i, r), (n, &row));
            n += 1;
            Ok(true)
        })
        .unwrap();
        assert_eq!(n, 3);
        let mut r = s.into_reader().unwrap();
        assert_eq!(r.next().unwrap(), Some(row));
    }

    #[test]
    fn temp_file_limit() {
        set_limit(Some(100));
        let mut s = Store::new(100.0);
        let e = (0..100000).find_map(|i| s.push(vec![Datum::Int4(i)]).err()).unwrap();
        assert_eq!(e.message, "temporary file size exceeds \"temp_file_limit\" (100kB)");
        drop(s);
        set_limit(None);
        assert_eq!(USED.with(|u| u.borrow().load(Atomic::Relaxed)), 0);
    }
}
