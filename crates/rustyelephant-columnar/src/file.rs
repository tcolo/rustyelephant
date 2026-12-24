//! Vortex files

use crate::{Batch, Column, Error, Field, Kind, Op, Pred, Result, Strings, Value, Values};
use std::path::Path;
use std::sync::LazyLock;
use vortex::VortexSessionDefault;
use vortex::array::arrays::extension::ExtensionArrayExt;
use vortex::array::arrays::struct_::StructArrayExt;
use vortex::array::arrays::{BoolArray, DecimalArray, PrimitiveArray, StructArray, VarBinViewArray};
use vortex::array::validity::Validity;
use vortex::array::{ArrayRef, Canonical, ExecutionCtx, IntoArray, VortexSessionExecute};
use vortex::buffer::{BitBuffer, Buffer};
use vortex::aggregates::stat_aggregate_fn;
use vortex::expr::stats::{Precision, Stat};
use vortex::dtype::{FieldPath, DType, DecimalDType, DecimalType, FieldNames, Nullability, PType, StructFields};
use vortex::extension::datetime::{AnyTemporal, Date, TemporalMetadata, TimeUnit, Timestamp};
use vortex::temporal::arrays::TemporalArray;
use vortex::error::{VortexError, VortexResult};
use vortex::layout::scan::scan_builder::ScanBuilder;
use vortex::expr::{BoundExpression, Expression, and_collect, col, eq, gt, gt_eq, is_not_null, is_null, lit, lt, lt_eq, not_eq, or_collect, pack, root, select};
use vortex::file::{BlockingWriter, OpenOptionsSessionExt, VortexFile, WriteOptionsSessionExt};
use vortex::io::runtime::BlockingRuntime;
use vortex::io::runtime::current::{CurrentThreadRuntime, CurrentThreadWorkerPool};
use vortex::io::session::RuntimeSessionExt;
use vortex::mask::Mask;
use vortex::scan::row_idx::row_idx;
use vortex::scan::strict_sorted_buffer::StrictSortedBuffer;
use vortex::scalar::{DecimalValue, Scalar};
use vortex::session::VortexSession;

/// 2000-01-01 since 1970-01-01
const EPOCH_DAYS: i32 = 10_957;
const EPOCH_MICROS: i64 = 946_684_800_000_000;

struct Runtime {
    session: VortexSession,
    runtime: CurrentThreadRuntime,
    /// they decode while the thread that reads works on what it has
    _workers: CurrentThreadWorkerPool,
}

static RUNTIME: LazyLock<Runtime> = LazyLock::new(|| {
    let runtime = CurrentThreadRuntime::new();
    let workers = runtime.new_pool();
    workers.set_workers_to_available_parallelism();
    Runtime { session: VortexSession::default().with_handle(runtime.handle()), runtime, _workers: workers }
});

impl From<VortexError> for Error {
    fn from(e: VortexError) -> Self {
        // (without the backtrace it may have)
        let text = e.to_string();
        Error::Data(text.lines().next().unwrap_or_default().trim().to_string())
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

fn dtype(kind: Kind) -> DType {
    let n = Nullability::Nullable;
    match kind {
        Kind::Bool => DType::Bool(n),
        Kind::Int2 => DType::Primitive(PType::I16, n),
        Kind::Int4 => DType::Primitive(PType::I32, n),
        Kind::Int8 => DType::Primitive(PType::I64, n),
        Kind::Float4 => DType::Primitive(PType::F32, n),
        Kind::Float8 => DType::Primitive(PType::F64, n),
        Kind::Decimal { precision, scale } => DType::Decimal(DecimalDType::new(precision, scale as i8), n),
        Kind::Text => DType::Utf8(n),
        Kind::Date => DType::Extension(Date::new(TimeUnit::Days, n).erased()),
        Kind::Timestamp => DType::Extension(Timestamp::new(TimeUnit::Microseconds, n).erased()),
        Kind::TimestampTz => DType::Extension(Timestamp::new_with_tz(TimeUnit::Microseconds, Some("UTC".into()), n).erased()),
    }
}

/// The kind of a column of a file, and how many microseconds its unit is
fn kind(t: &DType) -> Option<(Kind, i64)> {
    Some(match t {
        DType::Bool(_) => (Kind::Bool, 1),
        DType::Primitive(p, _) => match p {
            PType::I8 | PType::U8 | PType::I16 => (Kind::Int2, 1),
            PType::U16 | PType::I32 => (Kind::Int4, 1),
            PType::U32 | PType::I64 => (Kind::Int8, 1),
            PType::F32 => (Kind::Float4, 1),
            PType::F64 => (Kind::Float8, 1),
            _ => return None,
        },
        DType::Decimal(d, _) if d.precision() <= 38 && d.scale() >= 0 => (Kind::Decimal { precision: d.precision(), scale: d.scale() as u8 }, 1),
        DType::Utf8(_) => (Kind::Text, 1),
        DType::Extension(e) => match e.metadata_opt::<AnyTemporal>()? {
            TemporalMetadata::Date(TimeUnit::Days) => (Kind::Date, 1),
            TemporalMetadata::Timestamp(unit, tz) => {
                let unit = match unit {
                    TimeUnit::Microseconds => 1,
                    TimeUnit::Milliseconds => 1_000,
                    TimeUnit::Seconds => 1_000_000,
                    // PostgreSQL has none of these
                    _ => return None,
                };
                (if tz.is_some() { Kind::TimestampTz } else { Kind::Timestamp }, unit)
            }
            _ => return None,
        },
        _ => return None,
    })
}

/// A file that is open
pub struct File {
    file: VortexFile,
    fields: Vec<Field>,
    units: Vec<i64>,
}

impl File {
    pub fn open(path: &Path) -> Result<File> {
        // (its errors say what the file system said)
        if std::fs::metadata(path)?.is_dir() {
            return Err(std::io::Error::from(std::io::ErrorKind::IsADirectory).into());
        }
        drop(std::fs::File::open(path)?);
        let rt = &*RUNTIME;
        let file = rt.runtime.block_on(rt.session.open_options().open_path(path))?;
        let DType::Struct(s, Nullability::NonNullable) = file.dtype() else {
            return Err(Error::Data("the file is not a table".into()));
        };
        let (mut fields, mut units) = (Vec::new(), Vec::new());
        for (name, t) in s.names().iter().zip(s.fields()) {
            let Some((kind, unit)) = kind(&t) else {
                return Err(Error::Type { column: name.to_string(), what: t.to_string() });
            };
            fields.push(Field { name: name.to_string(), kind });
            units.push(unit);
        }
        Ok(File { file, fields, units })
    }

    pub fn fields(&self) -> &[Field] {
        &self.fields
    }

    pub fn rows(&self) -> u64 {
        self.file.row_count()
    }

    /// Can a condition be checked by the file? (A column in another unit
    /// than ours is not worth the trouble.)
    pub fn can_check(&self, p: &Pred) -> bool {
        let (Pred::Cmp { column, .. } | Pred::IsNull { column, .. } | Pred::In { column, .. }) = p;
        self.units[*column] == 1
    }

    fn filter(&self, p: &Pred) -> VortexResult<Expression> {
        let name = |c: &usize| col(self.fields[*c].name.as_str());
        Ok(match p {
            Pred::IsNull { column, negated: false } => is_null(name(column)),
            Pred::IsNull { column, negated: true } => is_not_null(name(column)),
            Pred::In { column, values } => {
                let each = values.iter().map(|v| Ok(eq(name(column), lit(self.scalar(*column, v)?)))).collect::<VortexResult<Vec<_>>>()?;
                or_collect(each).unwrap_or_else(|| lit(false))
            }
            Pred::Cmp { column, op, value } => {
                let (l, r) = (name(column), lit(self.scalar(*column, value)?));
                match op {
                    Op::Eq => eq(l, r),
                    Op::Ne => not_eq(l, r),
                    Op::Lt => lt(l, r),
                    Op::Le => lt_eq(l, r),
                    Op::Gt => gt(l, r),
                    Op::Ge => gt_eq(l, r),
                }
            }
        })
    }

    /// A value as the file has it
    fn scalar(&self, column: usize, value: &Value) -> VortexResult<Scalar> {
                let DType::Struct(s, _) = self.file.dtype() else { unreachable!("checked by open") };
                let t = s.fields().nth(column).expect("a column of the file").with_nullability(Nullability::NonNullable);
                let non = Nullability::NonNullable;
                Ok(match (value, &t) {
                    (Value::Int(v), DType::Extension(e)) => match self.fields[column].kind {
                        Kind::Date => Scalar::try_extension_ref(e.clone(), Scalar::primitive(*v as i32 + EPOCH_DAYS, non))?,
                        _ => Scalar::try_extension_ref(e.clone(), Scalar::primitive(*v + EPOCH_MICROS, non))?,
                    },
                    (Value::Int(v), _) => Scalar::primitive(*v, non).cast(&t)?,
                    (Value::Decimal(v), DType::Decimal(d, _)) => Scalar::decimal(DecimalValue::I128(*v), *d, non),
                    (Value::Text(v), _) => Scalar::utf8(v.as_str(), non),
                    _ => unreachable!("a value of the column's kind"),
                })
    }

    fn filters(&self, preds: &[Pred]) -> VortexResult<Option<BoundExpression>> {
        let all = and_collect(preds.iter().map(|p| self.filter(p)).collect::<VortexResult<Vec<_>>>()?);
        all.map(|f| f.bind(self.file.dtype()).and_then(|f| f.optimize_recursive())).transpose()
    }

    fn reader(&self, columns: &[usize], scan: ScanBuilder<ArrayRef>) -> Result<Reader> {
        let rt = &*RUNTIME;
        Ok(Reader {
            chunks: Box::new(scan.into_array_iter(&rt.runtime)?),
            columns: columns.iter().map(|&c| (self.fields[c].kind, self.units[c])).collect(),
            ctx: rt.session.create_execution_ctx(),
        })
    }

    /// The least and the greatest value of a column of integers, dates or
    /// timestamps, if the file says so
    pub fn bounds(&self, column: usize) -> Option<(i64, i64)> {
        let (stats, _) = self.file.file_stats()?.get_by_path(&FieldPath::from_name(self.fields[column].name.as_str()))?;
        let shift = match self.fields[column].kind {
            Kind::Date => EPOCH_DAYS as i64,
            Kind::Timestamp | Kind::TimestampTz => EPOCH_MICROS,
            _ => 0,
        };
        let end = |s: Stat| -> Option<i64> {
            // (an inexact one is a bound too)
            let v = match stats.get(&stat_aggregate_fn(s)?) {
                Precision::Exact(v) | Precision::Inexact(v) => v,
                Precision::Absent => return None,
            };
            let v = v.as_extension_opt().map(|e| e.to_storage_scalar()).unwrap_or(v);
            let p = v.as_primitive_opt()?;
            let v = match p.ptype() {
                PType::I8 => p.typed_value::<i8>()?.into(),
                PType::U8 => p.typed_value::<u8>()?.into(),
                PType::I16 => p.typed_value::<i16>()?.into(),
                PType::U16 => p.typed_value::<u16>()?.into(),
                PType::I32 => p.typed_value::<i32>()?.into(),
                PType::U32 => p.typed_value::<u32>()?.into(),
                PType::I64 => p.typed_value::<i64>()?,
                _ => return None,
            };
            v.checked_sub(shift)
        };
        (self.units[column] == 1).then_some(())?;
        Some((end(Stat::Min)?, end(Stat::Max)?))
    }

    /// Is there a row for which all the conditions are true?
    pub fn any(&self, preds: &[Pred]) -> Result<bool> {
        if preds.is_empty() {
            return Ok(self.rows() > 0);
        }
        let none = select(FieldNames::default(), root()).bind(self.file.dtype())?.optimize_recursive()?;
        let scan = self.file.scan()?.with_projection(none).with_some_filter(self.filters(preds)?).with_limit(1);
        Ok(self.reader(&[], scan)?.next().transpose()?.is_some_and(|b| b.len > 0))
    }

    /// As `scan`, of a range of the rows, with the number that each row has
    /// in the file
    pub fn scan_numbered(&self, columns: &[usize], preds: &[Pred], rows: std::ops::Range<u64>) -> Result<Numbered> {
        let mut parts: Vec<(String, Expression)> = columns.iter().enumerate().map(|(i, &c)| (i.to_string(), col(self.fields[c].name.as_str()))).collect();
        parts.push(("#".into(), row_idx()));
        let projection = pack(parts, Nullability::NonNullable).bind(self.file.dtype())?.optimize_recursive()?;
        let scan = self.file.scan()?.with_projection(projection).with_some_filter(self.filters(preds)?).with_row_range(rows);
        Ok(Numbered(self.reader(columns, scan)?))
    }

    /// Some columns of a range of the rows
    pub fn rows_between(&self, columns: &[usize], rows: std::ops::Range<u64>) -> Result<Reader> {
        let names: FieldNames = columns.iter().map(|&c| self.fields[c].name.as_str()).collect();
        let projection = select(names, root()).bind(self.file.dtype())?.optimize_recursive()?;
        let scan = self.file.scan()?.with_projection(projection).with_row_range(rows);
        self.reader(columns, scan)
    }

    /// Some columns of the rows with these numbers, which must ascend
    pub fn take(&self, columns: &[usize], rows: Vec<u64>) -> Result<Reader> {
        let names: FieldNames = columns.iter().map(|&c| self.fields[c].name.as_str()).collect();
        let projection = select(names, root()).bind(self.file.dtype())?.optimize_recursive()?;
        let scan = self.file.scan()?.with_projection(projection).with_row_indices(StrictSortedBuffer::try_new(rows.into())?);
        self.reader(columns, scan)
    }

    /// Some columns of the rows for which all the conditions are true, in
    /// the file's order
    pub fn scan(&self, columns: &[usize], preds: &[Pred]) -> Result<Reader> {
        let names: FieldNames = columns.iter().map(|&c| self.fields[c].name.as_str()).collect();
        let projection = select(names, root()).bind(self.file.dtype())?.optimize_recursive()?;
        let scan = self.file.scan()?.with_projection(projection).with_some_filter(self.filters(preds)?);
        self.reader(columns, scan)
    }
}

/// The batches of a scan, as large as the file has them
pub struct Reader {
    chunks: Box<dyn Iterator<Item = VortexResult<ArrayRef>>>,
    columns: Vec<(Kind, i64)>,
    ctx: ExecutionCtx,
}

impl Iterator for Reader {
    type Item = Result<Batch>;
    fn next(&mut self) -> Option<Result<Batch>> {
        let chunk = self.chunks.next()?;
        Some(chunk.map_err(Error::from).and_then(|c| self.batch(c)))
    }
}

/// The batches of a numbered scan
pub struct Numbered(Reader);

impl Iterator for Numbered {
    type Item = Result<(Batch, Buffer<u64>)>;
    fn next(&mut self) -> Option<Self::Item> {
        let chunk = self.0.chunks.next()?;
        Some(chunk.map_err(Error::from).and_then(|c| {
            let last = self.0.columns.len();
            let rows = c.clone().execute::<StructArray>(&mut self.0.ctx)?;
            let numbers = rows.unmasked_field(last).clone().execute::<PrimitiveArray>(&mut self.0.ctx)?.into_buffer::<u64>();
            Ok((self.0.batch(rows.into_array())?, numbers))
        }))
    }
}

impl Reader {
    fn batch(&mut self, chunk: ArrayRef) -> Result<Batch> {
        let len = chunk.len();
        let rows = chunk.execute::<StructArray>(&mut self.ctx)?;
        let mut columns = Vec::with_capacity(self.columns.len());
        for (i, &(kind, unit)) in self.columns.iter().enumerate() {
            columns.push(column(rows.unmasked_field(i).clone(), kind, unit, &mut self.ctx)?);
        }
        Ok(Batch { columns, len })
    }
}

fn column(a: ArrayRef, kind: Kind, unit: i64, ctx: &mut ExecutionCtx) -> Result<Column> {
    let len = a.len();
    let mut c = a.execute::<Canonical>(ctx)?;
    if let Canonical::Extension(e) = c {
        c = e.storage_array().clone().execute::<Canonical>(ctx)?;
    }
    let validity = match &c {
        Canonical::Bool(a) => a.validity()?,
        Canonical::Primitive(a) => a.validity()?,
        Canonical::Decimal(a) => a.validity()?,
        Canonical::VarBinView(a) => a.validity()?,
        _ => return Err(Error::Data("unexpected array in the file".into())),
    };
    let mask: Mask = validity.execute_mask(len, ctx)?;
    let valid: Option<Buffer<bool>> = (!mask.all_true()).then(|| mask.iter().collect());
    let ok = |i: usize| valid.as_ref().is_none_or(|v| v[i]);
    let bad = || Error::Data("timestamp out of range".into());
    let values = match (c, kind) {
        (Canonical::Bool(a), Kind::Bool) => Values::Bool(a.into_bit_buffer().iter().collect()),
        (Canonical::Primitive(a), Kind::Int2) => match a.ptype() {
            PType::I8 => Values::Int2(a.to_buffer::<i8>().iter().map(|&v| v.into()).collect()),
            PType::U8 => Values::Int2(a.to_buffer::<u8>().iter().map(|&v| v.into()).collect()),
            _ => Values::Int2(a.into_buffer()),
        },
        (Canonical::Primitive(a), Kind::Int4) if a.ptype() == PType::U16 => Values::Int4(a.to_buffer::<u16>().iter().map(|&v| v.into()).collect()),
        (Canonical::Primitive(a), Kind::Int4) => Values::Int4(a.into_buffer()),
        (Canonical::Primitive(a), Kind::Int8) if a.ptype() == PType::U32 => Values::Int8(a.to_buffer::<u32>().iter().map(|&v| v.into()).collect()),
        (Canonical::Primitive(a), Kind::Int8) => Values::Int8(a.into_buffer()),
        (Canonical::Primitive(a), Kind::Float4) => Values::Float4(a.into_buffer()),
        (Canonical::Primitive(a), Kind::Float8) => Values::Float8(a.into_buffer()),
        (Canonical::Primitive(a), Kind::Date) => Values::Date(a.to_buffer::<i32>().iter().map(|v| v.wrapping_sub(EPOCH_DAYS)).collect()),
        (Canonical::Primitive(a), Kind::Timestamp | Kind::TimestampTz) => {
            let from = a.to_buffer::<i64>();
            let v: Buffer<i64> = if unit == 1 {
                from.iter().map(|v| v.wrapping_sub(EPOCH_MICROS)).collect()
            } else {
                let one = |(i, v): (usize, &i64)| if ok(i) { v.checked_mul(unit).and_then(|v| v.checked_sub(EPOCH_MICROS)).ok_or_else(bad) } else { Ok(0) };
                from.iter().enumerate().map(one).collect::<Result<Vec<i64>>>()?.into()
            };
            if kind == Kind::Timestamp { Values::Timestamp(v) } else { Values::TimestampTz(v) }
        }
        (Canonical::Decimal(a), Kind::Decimal { scale, .. }) => {
            let v: Buffer<i128> = match a.values_type() {
                DecimalType::I8 => a.buffer::<i8>().iter().map(|&v| v.into()).collect(),
                DecimalType::I16 => a.buffer::<i16>().iter().map(|&v| v.into()).collect(),
                DecimalType::I32 => a.buffer::<i32>().iter().map(|&v| v.into()).collect(),
                DecimalType::I64 => a.buffer::<i64>().iter().map(|&v| v.into()).collect(),
                DecimalType::I128 => a.buffer::<i128>(),
                _ => return Err(Error::Data("decimal of more than 38 digits".into())),
            };
            Values::Decimal(v, scale)
        }
        (Canonical::VarBinView(a), Kind::Text) => {
            let views = a.resolved_views();
            let (mut text, mut ends) = (Vec::new(), Vec::with_capacity(len + 1));
            ends.push(0);
            for i in 0..len {
                if ok(i) {
                    text.extend_from_slice(views.bytes(i));
                }
                ends.push(u32::try_from(text.len()).map_err(|_| Error::Data("more than 4 GB of text in a block".into()))?);
            }
            Values::Text(Strings::new(String::from_utf8(text).map_err(|_| Error::Data("text that is not UTF-8".into()))?, ends))
        }
        _ => return Err(Error::Data("unexpected array in the file".into())),
    };
    Ok(Column { values, valid })
}

/// Write a file so that it is there complete or not at all, whatever
/// happens to the server or the machine: `fill` writes to another name, and
/// the file gets its own once its contents are on disk.
pub fn create_durable(path: &Path, fields: &[Field], fill: impl FnOnce(&mut Writer) -> Result<()>) -> Result<u64> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    // each writer has a name of its own: sessions are threads of one process
    let (part, to) = loop {
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut name = path.as_os_str().to_owned();
        name.push(format!(".{}.{n}.tmp", std::process::id()));
        // (one that is there is what a crash left behind)
        match std::fs::File::create_new(&name) {
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            r => break (std::path::PathBuf::from(name), r?),
        }
    };
    let run = || -> Result<u64> {
        let sync = to.try_clone()?;
        let mut w = Writer::new(to, fields);
        fill(&mut w)?;
        let rows = w.finish()?;
        sync.sync_all()?;
        std::fs::rename(&part, path)?;
        // the new name must survive too
        if let Some(dir) = path.parent() {
            std::fs::File::open(dir)?.sync_all()?;
        }
        Ok(rows)
    };
    run().inspect_err(|_| {
        let _ = std::fs::remove_file(&part);
    })
}

/// Writes a file, see `create_durable`
pub struct Writer {
    writer: BlockingWriter<'static, 'static, CurrentThreadRuntime>,
    names: FieldNames,
    kinds: Vec<Kind>,
    rows: u64,
}

impl Writer {
    pub fn new(to: std::fs::File, fields: &[Field]) -> Writer {
        let rt = &*RUNTIME;
        let names: FieldNames = fields.iter().map(|f| f.name.as_str()).collect();
        let types = StructFields::new(names.clone(), fields.iter().map(|f| dtype(f.kind)).collect());
        let writer = rt.session.write_options().blocking(&rt.runtime).writer(to, DType::Struct(types, Nullability::NonNullable));
        Writer { writer, names, kinds: fields.iter().map(|f| f.kind).collect(), rows: 0 }
    }

    pub fn push(&mut self, b: Batch) -> Result<()> {
        let len = b.len;
        self.rows += len as u64;
        let mut ctx = RUNTIME.session.create_execution_ctx();
        let fields = b.columns.into_iter().zip(&self.kinds).map(|(c, k)| array(c, *k, &mut ctx)).collect::<VortexResult<Vec<ArrayRef>>>()?;
        self.writer.push(StructArray::try_new(self.names.clone(), fields, len, Validity::NonNullable)?.into_array())?;
        Ok(())
    }

    /// The number of rows
    pub fn finish(self) -> Result<u64> {
        self.writer.finish()?;
        Ok(self.rows)
    }
}

fn array(c: Column, kind: Kind, ctx: &mut ExecutionCtx) -> VortexResult<ArrayRef> {
    let ok = |i: usize| c.is_valid(i);
    if let Values::Text(v) = &c.values {
        return Ok(VarBinViewArray::from_iter((0..v.len()).map(|i| ok(i).then(|| v.get(i))), DType::Utf8(Nullability::Nullable)).into_array());
    }
    let validity = match &c.valid {
        None => Validity::AllValid,
        Some(v) => Validity::from_bit_buffer(v.iter().copied().collect::<BitBuffer>(), Nullability::Nullable),
    };
    let micros = |v: Buffer<i64>, validity| PrimitiveArray::new(v.iter().map(|v| v.wrapping_add(EPOCH_MICROS)).collect::<Buffer<i64>>(), validity).into_array();
    Ok(match c.values {
        Values::Bool(v) => BoolArray::new(v.iter().copied().collect(), validity).into_array(),
        Values::Int2(v) => PrimitiveArray::new(v, validity).into_array(),
        Values::Int4(v) => PrimitiveArray::new(v, validity).into_array(),
        Values::Int8(v) => PrimitiveArray::new(v, validity).into_array(),
        Values::Float4(v) => PrimitiveArray::new(v, validity).into_array(),
        Values::Float8(v) => PrimitiveArray::new(v, validity).into_array(),
        Values::Decimal(v, _) => match kind {
            Kind::Decimal { precision, scale } => {
                // stored in the integers that its precision needs
                let t = DecimalDType::new(precision, scale as i8);
                match t.canonical_values_type() {
                    DecimalType::I8 => DecimalArray::try_new(v.iter().map(|&v| v as i8).collect::<Buffer<i8>>(), t, validity, ctx)?,
                    DecimalType::I16 => DecimalArray::try_new(v.iter().map(|&v| v as i16).collect::<Buffer<i16>>(), t, validity, ctx)?,
                    DecimalType::I32 => DecimalArray::try_new(v.iter().map(|&v| v as i32).collect::<Buffer<i32>>(), t, validity, ctx)?,
                    DecimalType::I64 => DecimalArray::try_new(v.iter().map(|&v| v as i64).collect::<Buffer<i64>>(), t, validity, ctx)?,
                    _ => DecimalArray::try_new(v, t, validity, ctx)?,
                }
                .into_array()
            }
            _ => unreachable!("a column of its kind"),
        },
        Values::Text(_) => unreachable!("done above"),
        Values::Date(v) => {
            let days = PrimitiveArray::new(v.iter().map(|v| v.wrapping_add(EPOCH_DAYS)).collect::<Buffer<i32>>(), validity).into_array();
            TemporalArray::new_date(days, TimeUnit::Days).into_array()
        }
        Values::Timestamp(v) => TemporalArray::new_timestamp(micros(v, validity), TimeUnit::Microseconds, None).into_array(),
        Values::TimestampTz(v) => TemporalArray::new_timestamp(micros(v, validity), TimeUnit::Microseconds, Some("UTC".into())).into_array(),
    })
}
