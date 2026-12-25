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

impl TempFile {
    fn create() -> PgResult<TempFile> {
        let dir = DIRECTORY.get().cloned().unwrap_or_else(crate::platform::temp_dir);
        let path = dir.join(format!("pgsql_tmp{}.{}", crate::platform::pid(), NEXT.fetch_add(1, Atomic::Relaxed)));
        let mut o = std::fs::OpenOptions::new();
        o.read(true).write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
        let file = o.open(&path).or_else(|_| std::fs::create_dir_all(&dir).and_then(|()| o.open(&path))).map_err(|e| failed("create", e))?;
        #[cfg(unix)]
        std::fs::remove_file(&path).map_err(|e| failed("unlink", e))?;
        Ok(TempFile { file, buf: Vec::new(), written: 0, used: USED.with(|u| u.borrow().clone()), path })
    }

    fn write(&mut self, bytes: &[u8]) -> PgResult<()> {
        self.buf.extend_from_slice(bytes);
        if self.buf.len() >= BUFFER { self.flush() } else { Ok(()) }
    }

    fn flush(&mut self) -> PgResult<()> {
        use std::io::Write;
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
        self.file.write_all(&self.buf).map_err(|e| failed("write to", e))?;
        self.used.fetch_add(n, Atomic::Relaxed);
        self.written += n;
        self.buf.clear();
        // (a buffer for each of many files would be much)
        self.buf.shrink_to(0);
        crate::interrupt::check_for_interrupts()
    }

    fn read_at(&self, buf: &mut [u8], at: u64) -> PgResult<()> {
        #[cfg(not(windows))]
        return crate::platform::FileExt::read_exact_at(&self.file, buf, at).map_err(|e| failed("read from", e));
        #[cfg(windows)]
        {
            let (mut done, mut at) = (0, at);
            while done < buf.len() {
                match std::os::windows::fs::FileExt::seek_read(&self.file, &mut buf[done..], at) {
                    Ok(0) => return Err(failed("read from", std::io::ErrorKind::UnexpectedEof.into())),
                    Ok(n) => (done, at) = (done + n, at + n as u64),
                    Err(e) => return Err(failed("read from", e)),
                }
            }
            Ok(())
        }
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

// ----------------------------------------------------------------------
// Rows in a file
// ----------------------------------------------------------------------

/// What codec.rs does not keep, since tables have no such values
const T_REG: u8 = 200;
const T_RECORD: u8 = 201;
const T_ARRAY: u8 = 202;
const T_RANGE: u8 = 203;
const T_MULTIRANGE: u8 = 204;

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
        codec::put_u32(&mut self.scratch, row.len() as u32);
        for d in row {
            encode(&mut self.scratch, d, &mut self.descs);
        }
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
        if !self.fill(f, 4)? {
            return Ok(None);
        }
        let n = u32::from_le_bytes(self.buf[self.used..self.used + 4].try_into().expect("four bytes")) as usize;
        self.used += 4;
        if !self.fill(f, n)? {
            return Err(bad());
        }
        let mut r = Reader::new(&self.buf[self.used..self.used + n]);
        self.used += n;
        let len = r.u32().ok_or_else(bad)? as usize;
        let mut row = Vec::with_capacity(len);
        for _ in 0..len {
            row.push(decode(&mut r, &f.descs).ok_or_else(bad)?);
        }
        Ok(Some(row))
    }

    /// Have `n` bytes in the buffer. False: the end
    fn fill(&mut self, f: &RowFile, n: usize) -> PgResult<bool> {
        let have = self.buf.len() - self.used;
        if have >= n {
            return Ok(true);
        }
        let left = f.file.written - self.at;
        if have == 0 && left == 0 {
            return Ok(false);
        }
        self.buf.drain(..self.used);
        self.used = 0;
        let more = (n - have).max(self.chunk).min(left as usize);
        self.buf.resize(have + more, 0);
        f.file.read_at(&mut self.buf[have..], self.at)?;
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
    let header = 15 + if nulls { row.len().div_ceil(8) } else { 0 };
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

/// Rows to sort: in memory as long as they fit, else in sorted runs on disk
/// that are merged. Equal rows stay in the order they came
pub struct RowSort {
    by: Vec<SortColumn>,
    limit: usize,
    /// only so many rows are wanted
    bound: Option<usize>,
    /// with the start of the first key: see [`start`]
    rows: Vec<(u64, Row)>,
    /// as tuplesort.c counts them, without the array of them
    bytes: usize,
    runs: Vec<RowFile>,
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
    let n = tuple_len(row);
    if bounded { n.next_power_of_two() + 8 } else { n.next_multiple_of(8) }
}

impl RowSort {
    pub fn new(by: Vec<SortColumn>, work_mem: f64, bound: Option<usize>) -> RowSort {
        RowSort { by, limit: work_mem as usize, bound, rows: vec![], bytes: 0, runs: vec![], tape: 0 }
    }

    pub fn push(&mut self, row: Row) -> PgResult<()> {
        self.bytes += sorted_len(&row, self.bound.is_some());
        self.rows.push((start(&self.by, &row), row));
        // (the rows that LIMIT cannot reach need not be kept)
        if let Some(n) = self.bound
            && self.rows.len() >= n.saturating_mul(2).max(1000)
        {
            self.sort();
            self.rows.truncate(n);
            self.bytes = self.rows.iter().map(|r| sorted_len(&r.1, true)).sum();
        }
        if self.bytes + 24 * self.rows.len().max(1024) > self.limit {
            self.dump()?;
        }
        Ok(())
    }

    fn sort(&mut self) {
        let by = &self.by;
        self.rows.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| compare(by, &a.1, &b.1)));
    }

    /// dumptuples(): a run of what is in memory
    fn dump(&mut self) -> PgResult<()> {
        self.sort();
        if let Some(n) = self.bound {
            self.rows.truncate(n);
        }
        let mut f = RowFile::create()?;
        let mut bytes = 0;
        for (_, r) in self.rows.drain(..) {
            bytes += tuple_len(&r) as u64 - 6;
            f.push(&r)?;
        }
        f.finish()?;
        self.tape += bytes;
        self.bytes = 0;
        self.runs.push(f);
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty() && self.runs.is_empty()
    }

    /// kB on disk, if it needed any
    pub fn disk(&self) -> Option<u64> {
        // (blocks with a trailer, the last ones of a few tapes not full)
        let left: usize = self.rows.iter().map(|r| tuple_len(&r.1) - 6).sum();
        (!self.runs.is_empty()).then(|| ((self.tape + left as u64).div_ceil(8176) + 2) * 8)
    }

    /// tuplesort_performsort() and the reading of all rows. The sort can be
    /// used again then
    pub fn finish(&mut self, out: &mut Out) -> PgResult<bool> {
        if self.runs.is_empty() {
            self.sort();
            self.bytes = 0;
            let mut rows = std::mem::take(&mut self.rows).into_iter();
            while let Some((_, r)) = rows.next() {
                // (sorted rows are all over the memory)
                ahead(rows.as_slice(), 12);
                if !out(r)? {
                    return Ok(false);
                }
            }
            return Ok(true);
        }
        if !self.rows.is_empty() {
            self.dump()?;
        }
        // tuplesort_merge_order(): so many runs at a time, neighbors first
        let order = (self.limit / BUFFER).clamp(6, 500);
        while self.runs.len() > order {
            let mut runs = std::mem::take(&mut self.runs).into_iter();
            loop {
                let some: Vec<RowFile> = runs.by_ref().take(order).collect();
                if some.is_empty() {
                    break;
                }
                let mut f = RowFile::create()?;
                merge(&self.by, some, &mut |r| {
                    f.push(&r)?;
                    Ok(true)
                })?;
                f.finish()?;
                self.runs.push(f);
            }
        }
        self.tape = 0;
        merge(&self.by, std::mem::take(&mut self.runs), out)
    }
}

/// mergeonerun()
fn merge(by: &[SortColumn], runs: Vec<RowFile>, out: &mut Out) -> PgResult<bool> {
    let chunk = (BUFFER * 8 / runs.len().max(1)).clamp(8192, BUFFER);
    let mut inputs: Vec<Position> = runs.iter().map(|_| Position::new(chunk)).collect();
    // a heap of the next row of each run
    type Next = (u64, Row, usize);
    let mut heap: Vec<Next> = Vec::with_capacity(runs.len());
    let less = |a: &Next, b: &Next| a.0.cmp(&b.0).then_with(|| compare(by, &a.1, &b.1)).then(a.2.cmp(&b.2)) == Ordering::Less;
    fn down(heap: &mut [Next], mut i: usize, less: &impl Fn(&Next, &Next) -> bool) {
        loop {
            let mut least = i;
            for c in [2 * i + 1, 2 * i + 2] {
                if c < heap.len() && less(&heap[c], &heap[least]) {
                    least = c;
                }
            }
            if least == i {
                return;
            }
            heap.swap(i, least);
            i = least;
        }
    }
    for (i, p) in inputs.iter_mut().enumerate() {
        if let Some(r) = p.next(&runs[i])? {
            heap.push((start(by, &r), r, i));
        }
    }
    for i in (0..heap.len() / 2).rev() {
        down(&mut heap, i, &less);
    }
    while let Some((_, _, i)) = heap.first() {
        let i = *i;
        let row = match inputs[i].next(&runs[i])? {
            Some(r) => std::mem::replace(&mut heap[0], (start(by, &r), r, i)).1,
            None => heap.swap_remove(0).1,
        };
        if !heap.is_empty() {
            down(&mut heap, 0, &less);
        }
        if !out(row)? {
            return Ok(false);
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(n: usize) -> Vec<Row> {
        (0..n).map(|i| vec![Datum::Int4((i * 7919 % 1009) as i32), if i % 5 == 0 { Datum::Null } else { Datum::Text(format!("t{}", i % 13)) }, Datum::Int8(i as i64)]).collect()
    }

    /// the same order from memory, from a few runs, and from merges of merges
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
        for mem in [1e9, 40000.0] {
            assert_eq!(sort(mem, Some(1500)).0[..1500], all[..1500]);
        }
        assert_eq!(USED.with(|u| u.borrow().load(Atomic::Relaxed)), 0);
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
