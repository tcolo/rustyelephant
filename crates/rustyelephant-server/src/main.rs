//! rustyelephant server: speaks the PostgreSQL v3 wire protocol (via pgwire) and
//! runs queries on the rustyelephant-core engine. One `Session` per connection,
//! like one backend process per connection in PostgreSQL.

mod connection;
mod fastpath;
mod hba;

use connection::Connection;

use std::collections::HashMap;
use std::fmt::Debug;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::{Sink, SinkExt, stream};
use tokio::net::{TcpListener, TcpStream};

use pgwire::api::auth::{
    StartupHandler, protocol_negotiation,
    save_startup_parameters_to_metadata,
};
use pgwire::api::portal::{Format, Portal};
use pgwire::api::query::{ExtendedQueryHandler, SimpleQueryHandler};
use pgwire::api::results::{
    DataRowEncoder, DescribePortalResponse, DescribeStatementResponse, FieldFormat, FieldInfo, QueryResponse,
    Response, Tag,
};
use pgwire::api::stmt::{QueryParser, StoredStatement};
use pgwire::api::store::PortalStore;
use pgwire::api::{
    ClientInfo, ClientPortalStore, METADATA_DATABASE, METADATA_USER, PgWireConnectionState, PidSecretKeyGenerator,
    RandomPidSecretKeyGenerator, Type,
};
use pgwire::error::{ErrorInfo, PgWireError, PgWireResult};
use pgwire::messages::response::{NoticeResponse, TransactionStatus};
use pgwire::messages::simplequery::Query;
use pgwire::messages::{PgWireBackendMessage, PgWireFrontendMessage};

use bytes::{BufMut, BytesMut};
use pgwire::api::cancel::CancelHandler;
use pgwire::messages::cancel::CancelRequest;
use rustyelephant_core::adt::rangetypes::Bound;
use rustyelephant_core::encoding;
use rustyelephant_core::error::PgResult;
use rustyelephant_core::plancache::Kept;
use rustyelephant_core::interrupt::Interrupt;
use rustyelephant_core::numeric::Numeric;
use pgwire::types::ToSqlText;
use pgwire::types::format::FormatOptions;
use postgres_types::{IsNull, ToSql, to_sql_checked};
use rustyelephant_core::plan::OutputColumn;
use rustyelephant_core::engine::TxnStatus;
use rustyelephant_core::{CopyIo, DataType, Database, Datum, ExecResult, PgError, Session, TxnEvent};
use pgwire::api::copy::CopyHandler;
use pgwire::api::results::CopyResponse;
use pgwire::messages::copy::{CopyData, CopyDone, CopyFail, CopyInResponse, CopyOutResponse};
use rustyelephant_core::dest::{DestReceiver, Notices};
use pgwire::api::portal::PortalExecutionState;
use pgwire::api::query::{send_describe_response, send_ready_for_query};
use pgwire::api::store::Entry;
use pgwire::messages::data::{DataRow, FieldDescription, RowDescription};
use pgwire::messages::extendedquery::{Close, CloseComplete, Describe, Execute, Parse, ParseComplete, TARGET_TYPE_BYTE_PORTAL, TARGET_TYPE_BYTE_STATEMENT};
use pgwire::messages::response::{CommandComplete, EmptyQueryResponse, NotificationResponse};

/// (what a panic has left behind is as good as before)
fn lock<T: ?Sized>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Per-connection state stored in pgwire's session extensions.
struct ConnSession {
    session: Mutex<Session>,
    /// outside the mutex, which a running statement holds
    interrupt: Interrupt,
    /// where the interrupt is registered, and its key there
    registry: Interrupts,
    key: CancelKey,
    /// after the session, whose end includes giving up its locks and
    /// temporary tables: pg_terminate_backend() can wait for that
    _backend: rustyelephant_core::interrupt::Backend,
    /// counts the sessions of the role
    _counted: Arc<()>,
    /// may the client get messages of NOTIFY? BUSY, IDLE or NEARLY
    state: std::sync::atomic::AtomicU8,
    connection: Arc<Connection>,
}

/// A message of the client is being answered
const BUSY: u8 = 0;
/// ReadyForQuery was sent, outside a transaction block
const IDLE: u8 = 1;
/// pgwire is about to send it
const NEARLY: u8 = 2;

impl Drop for ConnSession {
    fn drop(&mut self) {
        lock(&self.registry).remove(&self.key);
        self.interrupt.reset();
    }
}

impl ConnSession {
    /// Nothing is answered any more once the session was terminated:
    /// terminated() tells the client why and closes the connection
    async fn alive(&self) {
        if self.interrupt.is_terminated() {
            std::future::pending::<()>().await;
        }
    }

    /// The client has its ReadyForQuery: what came in the meantime, and from
    /// now on, is sent at once
    fn idle(&self) {
        self.state.store(IDLE, std::sync::atomic::Ordering::SeqCst);
        self.connection.messages.notify_one();
    }

    /// The same for a ReadyForQuery that pgwire sends when this handler is
    /// done
    fn nearly_idle(&self) {
        self.state.store(NEARLY, std::sync::atomic::Ordering::SeqCst);
    }

    /// Text output depends on the session (TimeZone, bytea_output): set
    /// this thread's output context from it. Call it right before encoding
    /// results.
    fn set_output_ctx(&self) {
        let s = lock(&self.session);
        s.enter_context();
        rustyelephant_core::adt::bytea::set_output_escape(s.bytea_escape());
    }
}

struct Backend {
    db: Arc<Database>,
    parser: Arc<OxideQueryParser>,
    pid_gen: RandomPidSecretKeyGenerator,
    /// the sessions' interrupts by pid and cancel key
    interrupts: Interrupts,
    /// by the client's address: what the task of the connection waits for
    connections: Connections,
    /// where pg_hba.conf is
    dir: Option<std::path::PathBuf>,
    /// a secret of this server's, for the exchanges with unknown roles
    secret: [u8; 32],
    /// by role: one reference for each of its sessions
    sessions: Mutex<HashMap<String, Arc<()>>>,
}

type CancelKey = (i32, bytes::Bytes);
type Connections = Arc<Mutex<HashMap<std::net::SocketAddr, Arc<Connection>>>>;
type Interrupts = Arc<Mutex<HashMap<CancelKey, Interrupt>>>;

/// Runs for a cancel request (psql's Ctrl-C)
#[async_trait]
impl CancelHandler for Backend {
    async fn on_cancel_request(&self, r: CancelRequest) {
        if let Some(i) = lock(&self.interrupts).get(&(r.pid, r.secret_key.to_bytes())) {
            i.cancel();
        }
    }
}

impl Backend {
    /// The session of a client that has logged in
    fn session<C: ClientInfo>(&self, client: &C) -> Arc<ConnSession> {
        let s = client.session_extensions().get::<ConnSession>().expect("the client has logged in");
        s.state.store(BUSY, std::sync::atomic::Ordering::SeqCst);
        s
    }

    /// The client is who it says: start its session, if it may have one
    fn log_in<C: ClientInfo>(&self, client: &C, user: &str) -> Result<Arc<ConnSession>, PgWireError> {
        let counted = lock(&self.sessions).entry(user.to_string()).or_default().clone();
        let login = rustyelephant_core::roles::admit(&self.db, user, Arc::strong_count(&counted) - 1).map_err(fatal_error)?;
        // InitPostgres(): only who has logged in, and as a role that is
        // there, gets to know it
        let database = client.metadata().get(METADATA_DATABASE).filter(|d| !d.is_empty()).map_or(user, String::as_str);
        if database != self.db.name {
            let hint = format!("This server has one database, \"{}\".", self.db.name);
            return Err(fatal_error(PgError::new("3D000", format!("database \"{database}\" does not exist")).with_hint(hint)));
        }
        let (pid, secret) = client.pid_and_secret_key();
        let key = (pid, secret.to_bytes());
        let mut s = Session::new(self.db.clone(), user);
        s.info.pid = pid;
        let activity = Arc::new(rustyelephant_core::interrupt::Activity::new(pid, login.oid, Some(client.socket_addr())));
        let _ = activity.number.set(s.number());
        s.info.activity = activity.clone();
        s.logged_in(&login);
        // process_startup_options(): the switches, then the other settings
        let given = client.metadata();
        let options = given.get("options").map(|o| startup_switches(o)).transpose().map_err(fatal_error)?.unwrap_or_default();
        let others = given.iter().filter(|(k, _)| !matches!(k.as_str(), "user" | "database" | "options" | "replication") && !k.starts_with("_pq_."));
        for (k, v) in options.iter().map(|(k, v)| (k, v)).chain(others) {
            s.set_startup_param(k, v).map_err(fatal_error)?;
        }
        lock(&self.interrupts).insert(key.clone(), s.interrupt.clone());
        let Some(connection) = self.connection(client) else { return Err(fatal_error(connection::lost())) };
        let _ = connection.out.interrupt.set(s.interrupt.clone());
        // (the connection has the interrupt: it must not have the connection)
        let c = Arc::downgrade(&connection);
        s.interrupt.on_termination(move || c.upgrade().iter().for_each(|c| c.over.notify_one()));
        let c = Arc::downgrade(&connection);
        self.db.storage.notifications.on_message(pid, move || c.upgrade().iter().for_each(|c| c.messages.notify_one()));
        let _backend = rustyelephant_core::interrupt::Backend::register(&s.interrupt, activity);
        let sess = ConnSession { _backend, _counted: counted, interrupt: s.interrupt.clone(), registry: self.interrupts.clone(), key, session: Mutex::new(s), state: Default::default(), connection: connection.clone() };
        client.session_extensions().insert(sess);
        let sess = self.session(client);
        *lock(&connection.session) = Some(Arc::downgrade(&sess));
        Ok(sess)
    }

    fn connection<C: ClientInfo>(&self, client: &C) -> Option<Arc<Connection>> {
        lock(&self.connections).get(&client.socket_addr()).cloned()
    }

    /// ProcessNotifyInterrupt(), before a ReadyForQuery
    async fn send_notifications<C>(&self, client: &mut C, sess: &ConnSession) -> PgWireResult<()>
    where
        C: Sink<PgWireBackendMessage> + Unpin + Send,
        PgWireError: From<<C as Sink<PgWireBackendMessage>>::Error>,
    {
        loop {
            let more = self.db.storage.notifications.read(sess.key.0);
            if more.is_empty() {
                return Ok(());
            }
            for n in more {
                client.feed(PgWireBackendMessage::NotificationResponse(NotificationResponse::new(n.pid, n.channel, n.payload))).await?;
            }
        }
    }

    /// The session, about to run a statement that can be cancelled
    fn session_for_statement<C: ClientInfo>(&self, client: &C) -> Arc<ConnSession> {
        let s = self.session(client);
        s.interrupt.clear();
        s
    }
}

// ----------------------------------------------------------------------
// Startup and authentication (libpq/auth.c; the methods are in hba.rs)
// ----------------------------------------------------------------------

/// pg_split_opts() and the -c and -- switches of process_postgres_switches()
fn startup_switches(options: &str) -> Result<Vec<(String, String)>, PgError> {
    let mut args = vec![];
    let mut cur: Option<String> = None;
    let mut chars = options.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => cur.get_or_insert_default().extend(chars.next()),
            c if c.is_ascii_whitespace() => args.extend(cur.take()),
            c => cur.get_or_insert_default().push(c),
        }
    }
    args.extend(cur);
    let mut out = vec![];
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        let (sw, opt) = if let Some(o) = a.strip_prefix("--") {
            ("--", o.to_string())
        } else if let Some(o) = a.strip_prefix("-c") {
            ("-c ", if o.is_empty() { it.next().unwrap_or_default() } else { o.to_string() })
        } else if a == "-e" {
            ("-c ", "datestyle=euro".into())
        } else {
            return Err(PgError::new("42601", format!("invalid command-line argument for server process: {a}")).with_hint("Try \"postgres --help\" for more information."));
        };
        let Some((n, v)) = opt.split_once('=') else {
            return Err(PgError::new("42601", format!("{sw}{opt} requires a value")));
        };
        out.push((n.replace('-', "_"), v.to_string()));
    }
    Ok(out)
}

fn fatal_error(e: PgError) -> PgWireError {
    let mut i = to_wire_error(e);
    i.severity = "FATAL".into();
    PgWireError::UserError(Box::new(i))
}

/// The exchange with a client that has to prove who it is
struct Proving(Mutex<hba::Exchanging>);

impl Backend {
    /// ClientAuthentication(): what to ask of the client. None: nothing
    fn challenge<C: ClientInfo>(&self, client: &C) -> Result<Option<pgwire::messages::startup::Authentication>, PgWireError> {
        use hba::Method;
        let user = client.metadata().get(METADATA_USER).cloned().unwrap_or_default();
        if user.is_empty() {
            return Err(hba::fatal("28000", "no PostgreSQL user name specified in startup packet".into()));
        }
        let database = client.metadata().get(METADATA_DATABASE).filter(|d| !d.is_empty()).cloned().unwrap_or_else(|| user.clone());
        let login = rustyelephant_core::roles::login(&self.db, &user).map_err(fatal_error)?;
        let rules = hba::Rules::read(self.dir.as_deref()).map_err(|e| {
            eprintln!("could not load {e}");
            hba::fatal("F0000", "could not load pg_hba.conf".into())
        })?;
        let ip = client.socket_addr().ip();
        let who = || format!("host \"{}\", user \"{user}\", database \"{database}\", no encryption", ip.to_canonical());
        let stored = login.as_ref().and_then(|l| l.password.clone());
        match rules.method(ip, &database, &user, login.as_ref()) {
            None => Err(hba::fatal("28000", format!("no pg_hba.conf entry for {}", who()))),
            Some(Method::Reject) => Err(hba::fatal("28000", format!("pg_hba.conf rejects connection for {}", who()))),
            Some(Method::Trust) => Ok(None),
            Some(m) => {
                let (x, ask) = hba::Exchanging::start(m, &user, stored);
                client.session_extensions().insert(Proving(Mutex::new(x)));
                Ok(Some(ask))
            }
        }
    }

    async fn enter<C>(&self, client: &mut C) -> PgWireResult<()>
    where
        C: ClientInfo + Sink<PgWireBackendMessage> + Unpin + Send,
        C::Error: Debug,
        PgWireError: From<<C as Sink<PgWireBackendMessage>>::Error>,
    {
        let user = client.metadata().get(METADATA_USER).cloned().unwrap_or_default();
        let sess = self.log_in(client, &user)?;
        client.feed(PgWireBackendMessage::Authentication(pgwire::messages::startup::Authentication::Ok)).await?;
        let params = lock(&sess.session).settings_to_report();
        for (k, v) in params {
            client.feed(PgWireBackendMessage::ParameterStatus(pgwire::messages::startup::ParameterStatus::new(k.into(), v))).await?;
        }
        let (pid, key) = client.pid_and_secret_key();
        client.feed(PgWireBackendMessage::BackendKeyData(pgwire::messages::startup::BackendKeyData::new(pid, key))).await?;
        let notices = caught(|| lock(&sess.session).on_login())?.map_err(fatal_error)?;
        send_notices(client, &notices).await?;
        send_ready_for_query(client, TransactionStatus::Idle).await?;
        client.set_state(PgWireConnectionState::ReadyForQuery);
        Ok(())
    }

    async fn authenticate<C>(&self, client: &mut C, message: PgWireFrontendMessage) -> PgWireResult<()>
    where
        C: ClientInfo + Sink<PgWireBackendMessage> + Unpin + Send,
        C::Error: Debug,
        PgWireError: From<<C as Sink<PgWireBackendMessage>>::Error>,
    {
        match message {
            PgWireFrontendMessage::Startup(ref startup) => {
                protocol_negotiation(client, startup).await?;
                save_startup_parameters_to_metadata(client, startup);
                let (pid, key) = self.pid_gen.generate(client);
                client.set_pid_and_secret_key(pid, key);
                match self.challenge(client)? {
                    None => self.enter(client).await,
                    Some(ask) => {
                        client.set_state(PgWireConnectionState::AuthenticationInProgress);
                        Ok(client.send(PgWireBackendMessage::Authentication(ask)).await?)
                    }
                }
            }
            PgWireFrontendMessage::PasswordMessageFamily(m) => {
                let Some(p) = client.session_extensions().get::<Proving>() else { return Err(hba::fatal("08P01", "unexpected password message".into())) };
                let reply = lock(&p.0).answer(m, &self.secret)?;
                match reply {
                    hba::Reply::Ask(a) => Ok(client.send(PgWireBackendMessage::Authentication(a)).await?),
                    hba::Reply::In(last) => {
                        if let Some(a) = last {
                            client.feed(PgWireBackendMessage::Authentication(a)).await?;
                        }
                        self.enter(client).await
                    }
                }
            }
            _ => Err(hba::fatal("08P01", "expected a password response".into())),
        }
    }
}

#[async_trait]
impl StartupHandler for Backend {
    async fn on_startup<C>(&self, client: &mut C, message: PgWireFrontendMessage) -> PgWireResult<()>
    where
        C: ClientInfo + Sink<PgWireBackendMessage> + Unpin + Send,
        C::Error: Debug,
        PgWireError: From<<C as Sink<PgWireBackendMessage>>::Error>,
    {
        let Err(e) = self.authenticate(client, message).await else { return Ok(()) };
        let Some(connection) = self.connection(client) else { return Err(e) };
        // Nothing more is read from a client that was refused: its
        // thread drops the connection (returned, the error would leave
        // the connection ready for queries)
        client.send(PgWireBackendMessage::ErrorResponse(ErrorInfo::from(e).into())).await?;
        client.flush().await?;
        connection.refused.store(true, std::sync::atomic::Ordering::SeqCst);
        connection.over.notify_one();
        std::future::pending().await
    }
}

// ----------------------------------------------------------------------
// Type and value conversion
// ----------------------------------------------------------------------

fn pg_type(t: &DataType) -> Type {
    // (the client asks the catalog what a user's type is)
    Type::from_oid(t.oid()).unwrap_or_else(|| Type::new(String::new(), t.oid(), postgres_types::Kind::Simple, String::new()))
}

fn hint_from_type(t: &Option<Type>) -> Option<DataType> {
    // a user's type: Session::describe() finds out which kind it is
    if let Some(t) = t.as_ref().filter(|t| t.oid() >= rustyelephant_core::pgcat::FIRST_NORMAL_OID) {
        return Some(DataType::Enum(t.oid()));
    }
    let t = t.as_ref()?;
    Some(match *t {
        Type::BOOL => DataType::Bool,
        Type::INT2 => DataType::Int2,
        Type::INT4 => DataType::Int4,
        Type::INT8 => DataType::Int8,
        Type::FLOAT4 => DataType::Float4,
        Type::FLOAT8 => DataType::Float8,
        Type::NUMERIC => DataType::Numeric(None),
        Type::TEXT => DataType::Text,
        Type::BYTEA => DataType::Bytea,
        Type::VARCHAR => DataType::Varchar(None),
        Type::BPCHAR => DataType::Char(1),
        Type::DATE => DataType::Date,
        Type::TIME => DataType::Time(None),
        Type::TIMETZ => DataType::TimeTz(None),
        Type::TIMESTAMP => DataType::Timestamp(None),
        Type::TIMESTAMPTZ => DataType::TimestampTz(None),
        Type::INTERVAL => DataType::Interval,
        Type::OID => DataType::Oid,
        Type::NAME => DataType::Name,
        ref other => match rustyelephant_core::syscat::type_by_oid(other.oid()) {
            Some(t) => t,
            None => return None,
        },
    })
}

fn field_info(cols: &[OutputColumn], format: &Format) -> Vec<FieldInfo> {
    cols.iter()
        .enumerate()
        .map(|(i, c)| FieldInfo::new(c.name.clone(), c.table_oid.map(|o| o as i32), c.attnum, pg_type(&c.ty), format.format_for(i)))
        .collect()
}

fn to_wire_error(e: PgError) -> ErrorInfo {
    let mut info = ErrorInfo::new("ERROR".to_string(), e.sqlstate.to_string(), e.message);
    info.detail = e.detail;
    info.hint = e.hint;
    let position = e.position.map(|p| p.to_string());
    match e.extra {
        Some(x) => {
            match x.query {
                Some(q) => (info.internal_position, info.internal_query) = (position, Some(q)),
                None => info.position = position,
            }
            [info.schema, info.table, info.column, info.datatype, info.constraint] = x.names;
        }
        None => info.position = position,
    }
    info.where_context = e.context;
    info
}

fn user_error(e: PgError) -> PgWireError {
    PgWireError::UserError(Box::new(to_wire_error(e)))
}

/// NUMERIC in binary wire format (numeric_send): ndigits, weight, sign,
/// dscale, then base-10000 digits.
#[derive(Debug)]
struct NumericWire(Numeric);

impl ToSql for NumericWire {
    fn to_sql(&self, _ty: &Type, out: &mut BytesMut) -> Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
        let (weight, sign, dscale, digits) = self.0.to_nbase();
        out.put_i16(digits.len() as i16);
        out.put_i16(weight);
        out.put_u16(sign);
        out.put_u16(dscale);
        for d in digits {
            out.put_i16(d);
        }
        Ok(IsNull::No)
    }
    fn accepts(ty: &Type) -> bool {
        *ty == Type::NUMERIC
    }
    to_sql_checked!();
}

impl ToSqlText for NumericWire {
    fn to_sql_text(&self, _ty: &Type, out: &mut BytesMut, _o: &FormatOptions) -> Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
        out.put_slice(self.0.to_string().as_bytes());
        Ok(IsNull::No)
    }
}

/// Pre-encoded binary value (date/time types: PostgreSQL's send format).
#[derive(Debug)]
struct RawWire(Vec<u8>);

impl ToSql for RawWire {
    fn to_sql(&self, _ty: &Type, out: &mut BytesMut) -> Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
        out.put_slice(&self.0);
        Ok(IsNull::No)
    }
    fn accepts(_ty: &Type) -> bool {
        true
    }
    to_sql_checked!();
}

impl ToSqlText for RawWire {
    fn to_sql_text(&self, _ty: &Type, out: &mut BytesMut, _o: &FormatOptions) -> Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
        out.put_slice(&self.0);
        Ok(IsNull::No)
    }
}

/// Binary send format of any datum (the typsend functions).
fn datum_send(d: &Datum) -> PgResult<Option<Vec<u8>>> {
    Ok(Some(match d {
        Datum::Null => return Ok(None),
        Datum::Bool(v) => vec![*v as u8],
        Datum::Int2(v) => v.to_be_bytes().to_vec(),
        Datum::Int4(v) => v.to_be_bytes().to_vec(),
        Datum::Int8(v) => v.to_be_bytes().to_vec(),
        Datum::Float4(v) => v.to_be_bytes().to_vec(),
        Datum::Float8(v) => v.to_be_bytes().to_vec(),
        Datum::Text(v) => encoding::to_client(v)?.into_owned(),
        // jsonb_send: a version byte, then the text
        Datum::Jsonb(j) => {
            let mut b = vec![1u8];
            b.extend_from_slice(&encoding::to_client(&j.to_text())?);
            b
        }
        // jsonpath_send: likewise
        Datum::JsonPath(p) => [&[1], &*encoding::to_client(&p.to_string())?].concat(),
        // byteasend: the bytes themselves
        Datum::Bytea(v) => v.to_vec(),
        Datum::Geo(g) => rustyelephant_core::adt::geo::send(g),
        Datum::Basic(b) => rustyelephant_core::adt::basic::send(b),
        Datum::TsVector(v) => rustyelephant_core::adt::tsvector::send(v)?,
        Datum::TsQuery(q) => rustyelephant_core::adt::tsquery::send(q)?,
        Datum::Numeric(n) => {
            let mut b = BytesMut::new();
            NumericWire(n.clone()).to_sql(&Type::NUMERIC, &mut b).map_err(|e| PgError::new("XX000", e.to_string()))?;
            b.to_vec()
        }
        Datum::Oid(o) | Datum::Reg(o, _) => o.to_be_bytes().to_vec(),
        // varbit_send: the bit length, then the bytes
        Datum::Bit(v) => {
            let mut b = (v.len as i32).to_be_bytes().to_vec();
            b.extend_from_slice(&v.bytes);
            b
        }
        Datum::Array(a) => {
            // array_send: ndim, has-null flag, element type, dims, elements
            let mut b = Vec::new();
            let dims = a.dimensions();
            b.extend_from_slice(&(dims.len() as i32).to_be_bytes());
            b.extend_from_slice(&(a.items.iter().any(|x| x.is_null()) as i32).to_be_bytes());
            b.extend_from_slice(&a.elem_oid.to_be_bytes());
            for (len, lower) in dims {
                b.extend_from_slice(&len.to_be_bytes());
                b.extend_from_slice(&lower.to_be_bytes());
            }
            for it in &a.items {
                match datum_send(it)? {
                    None => b.extend_from_slice(&(-1i32).to_be_bytes()),
                    Some(v) => {
                        b.extend_from_slice(&(v.len() as i32).to_be_bytes());
                        b.extend_from_slice(&v);
                    }
                }
            }
            b
        }
        // range_send, multirange_send
        Datum::Range(r) => span_send(r.span.as_ref())?,
        Datum::Multirange(m) => {
            let mut b = (m.ranges.len() as i32).to_be_bytes().to_vec();
            for r in &m.ranges {
                let v = span_send(Some(r))?;
                b.extend_from_slice(&(v.len() as i32).to_be_bytes());
                b.extend_from_slice(&v);
            }
            b
        }
        Datum::Record(r) => {
            // record_send: the number of columns; type, length and value of each
            let mut b = (r.vals.len() as i32).to_be_bytes().to_vec();
            for (v, (_, ty)) in r.vals.iter().zip(r.desc().iter()) {
                b.extend_from_slice(&ty.oid().to_be_bytes());
                match datum_send(v)? {
                    None => b.extend_from_slice(&(-1i32).to_be_bytes()),
                    Some(v) => {
                        b.extend_from_slice(&(v.len() as i32).to_be_bytes());
                        b.extend_from_slice(&v);
                    }
                }
            }
            b
        }
        other => return Ok(datetime_send(other)),
    }))
}

/// The flags of a range, and its bounds, each behind its length
fn span_send(s: Option<&(Bound, Bound)>) -> PgResult<Vec<u8>> {
    let mut b = vec![rustyelephant_core::adt::rangetypes::flags(s)];
    for v in s.iter().flat_map(|(l, u)| [&l.val, &u.val]).flatten() {
        let v = datum_send(v)?.unwrap_or_default();
        b.extend_from_slice(&(v.len() as i32).to_be_bytes());
        b.extend_from_slice(&v);
    }
    Ok(b)
}

/// range_recv(): None if the bytes are not a range
fn span_recv(oid: u32, elem: &DataType, b: &[u8]) -> Option<Result<rustyelephant_core::adt::rangetypes::Span, PgError>> {
    let (flags, mut rest) = b.split_first()?;
    let mut bound = |inc: u8, inf: u8| -> Option<Bound> {
        if flags & (inf | 0x01) != 0 {
            return Some(Bound { val: None, inc: false });
        }
        let len = u32::from_be_bytes(rest.get(..4)?.try_into().ok()?) as usize;
        let v = rest.get(4..4usize.checked_add(len)?)?;
        rest = &rest[4 + len..];
        Some(Bound { val: Some(value_recv(elem, v)?), inc: flags & inc != 0 })
    };
    let (lower, upper) = (bound(0x02, 0x08)?, bound(0x04, 0x10)?);
    if !rest.is_empty() {
        return None;
    }
    Some(if flags & 0x01 != 0 { Ok(None) } else { rustyelephant_core::adt::rangetypes::make(oid, lower, upper) })
}

/// range_recv() and multirange_recv() of the built-in types
fn range_recv(ty: &DataType, b: &[u8]) -> Result<Datum, PgError> {
    use rustyelephant_core::adt::rangetypes as rt;
    let bad = || PgError::new("22P03", "invalid binary range parameter");
    let elem = rt::subtype(ty).ok_or_else(bad)?;
    match ty {
        DataType::Multirange(oid) => {
            let range = rustyelephant_core::pgcat::get_multirange_range(*oid);
            let mut spans = Vec::new();
            let n = u32::from_be_bytes(b.get(..4).ok_or_else(bad)?.try_into().map_err(|_| bad())?);
            let mut rest = &b[4..];
            for _ in 0..n {
                let len = u32::from_be_bytes(rest.get(..4).ok_or_else(bad)?.try_into().map_err(|_| bad())?) as usize;
                let v = rest.get(4..4usize.saturating_add(len)).ok_or_else(bad)?;
                rest = &rest[4 + len..];
                spans.push(span_recv(range, &elem, v).ok_or_else(bad)??);
            }
            if rest.is_empty() { rt::multirange(*oid, spans) } else { Err(bad()) }
        }
        t => Ok(rt::range(t.oid(), span_recv(t.oid(), &elem, b).ok_or_else(bad)??)),
    }
}

/// json_recv / jsonb_recv (whose binary format has a version byte), or a
/// text parameter
fn json_recv(b: &[u8], ty: &DataType, binary: bool) -> Result<Datum, PgError> {
    let b = match (ty, binary) {
        (DataType::Jsonb | DataType::JsonPath, true) => match b.split_first() {
            Some((1, rest)) => rest,
            v => return Err(PgError::new("XX000", format!("unsupported {} version number {}", ty.name(), v.map_or(0, |x| *x.0)))),
        },
        _ => b,
    };
    let s = if binary { encoding::from_client(b)? } else { String::from_utf8_lossy(b) };
    rustyelephant_core::types::datum_from_text(&s, ty)
}

/// array_recv for arrays of simple element types.
fn array_recv(elem: &DataType, b: &[u8]) -> Option<Datum> {
    let i32at = |i: usize| b.get(i..i + 4).map(|x| i32::from_be_bytes(x.try_into().unwrap()));
    let ndim = i32at(0)?;
    let mut items = Vec::new();
    if ndim == 0 {
        return Some(rustyelephant_core::types::ArrayVal::new(items, elem));
    }
    if !(1..=6).contains(&ndim) {
        return None;
    }
    let mut dims = Vec::new();
    let mut n = 1i64;
    for k in 0..ndim as usize {
        let (len, lower) = (i32at(12 + 8 * k)?, i32at(16 + 8 * k)?);
        n = n.saturating_mul(len as i64);
        if len < 0 || n > 134_217_727 || lower.checked_add(len).is_none() {
            return None;
        }
        dims.push((len, lower));
    }
    let mut pos = 12 + 8 * ndim as usize;
    for _ in 0..n {
        let len = i32at(pos)?;
        pos += 4;
        if len < 0 {
            items.push(Datum::Null);
            continue;
        }
        let v = b.get(pos..pos + len as usize)?;
        pos += len as usize;
        items.push(value_recv(elem, v)?);
    }
    // (nothing may be left)
    if pos != b.len() {
        return None;
    }
    Some(Datum::Array(std::sync::Arc::new(rustyelephant_core::types::ArrayVal::with_dims(items, &dims, elem.oid()))))
}

/// tsvectorrecv() and tsqueryrecv()
fn text_search_recv(ty: &DataType, v: &[u8]) -> Result<Datum, PgError> {
    use rustyelephant_core::adt::{tsquery, tsvector};
    Ok(match ty {
        DataType::TsVector => tsvector::datum(tsvector::recv(v)?),
        _ => Datum::TsQuery(std::sync::Arc::new(tsquery::recv(v)?)),
    })
}

/// The receive functions of what arrays and ranges are of
fn value_recv(elem: &DataType, v: &[u8]) -> Option<Datum> {
        Some(match elem {
            DataType::Range(_) | DataType::Multirange(_) => range_recv(elem, v).ok()?,
            DataType::Geo(g) => rustyelephant_core::adt::geo::datum(rustyelephant_core::adt::geo::recv(*g, v).ok()?),
            DataType::TsVector | DataType::TsQuery => text_search_recv(elem, v).ok()?,
            DataType::Basic(b) => rustyelephant_core::adt::basic::recv(*b, v).ok()?,
            DataType::Bool => Datum::Bool(*v.first()? != 0),
            DataType::Int2 => Datum::Int2(i16::from_be_bytes(v.try_into().ok()?)),
            DataType::Int4 => Datum::Int4(i32::from_be_bytes(v.try_into().ok()?)),
            DataType::Int8 => Datum::Int8(i64::from_be_bytes(v.try_into().ok()?)),
            DataType::Float4 => Datum::Float4(f32::from_be_bytes(v.try_into().ok()?)),
            DataType::Float8 => Datum::Float8(f64::from_be_bytes(v.try_into().ok()?)),
            DataType::Oid => Datum::Oid(u32::from_be_bytes(v.try_into().ok()?)),
            DataType::Numeric(_) => Datum::Numeric(numeric_recv(v)?),
            t if t.is_string() => Datum::Text(encoding::from_client(v).ok()?.into_owned()),
            DataType::Json | DataType::Jsonb | DataType::JsonPath => json_recv(v, elem, true).ok()?,
            t => datetime_recv(t, v)?,
        })
}

/// date_send / time_send / timestamp_send / interval_send
fn datetime_send(d: &Datum) -> Option<Vec<u8>> {
    Some(match d {
        Datum::Date(v) => v.to_be_bytes().to_vec(),
        // timetz_send: the zone in seconds west
        Datum::TimeTz(t, z) => [&t.to_be_bytes()[..], &(-z).to_be_bytes()[..]].concat(),
        Datum::Time(v) | Datum::Timestamp(v) | Datum::TimestampTz(v) => v.to_be_bytes().to_vec(),
        Datum::Interval(v) => {
            let mut b = v.micros.to_be_bytes().to_vec();
            b.extend_from_slice(&v.days.to_be_bytes());
            b.extend_from_slice(&v.months.to_be_bytes());
            b
        }
        _ => return None,
    })
}

fn datetime_recv(dt: &DataType, b: &[u8]) -> Option<Datum> {
    let i64be = |x: &[u8]| x.get(..8).map(|y| i64::from_be_bytes(y.try_into().unwrap()));
    Some(match dt {
        DataType::Date => Datum::Date(i32::from_be_bytes(b.get(..4)?.try_into().ok()?)),
        DataType::Time(_) => Datum::Time(i64be(b)?),
        DataType::TimeTz(_) => Datum::TimeTz(i64be(b.get(..8)?)?, -i32::from_be_bytes(b.get(8..12)?.try_into().ok()?)),
        DataType::Timestamp(_) => Datum::Timestamp(i64be(b)?),
        DataType::TimestampTz(_) => Datum::TimestampTz(i64be(b)?),
        DataType::Interval => Datum::Interval(rustyelephant_core::datetime::Interval {
            micros: i64be(b)?,
            days: i32::from_be_bytes(b.get(8..12)?.try_into().ok()?),
            months: i32::from_be_bytes(b.get(12..16)?.try_into().ok()?),
        }),
        _ => return None,
    })
}

fn numeric_recv(b: &[u8]) -> Option<Numeric> {
    if b.len() < 8 {
        return None;
    }
    let rd = |i: usize| i16::from_be_bytes([b[i], b[i + 1]]);
    let n = rd(0) as usize;
    let weight = rd(2);
    let sign = rd(4) as u16;
    let dscale = rd(6) as u16;
    if b.len() < 8 + 2 * n {
        return None;
    }
    let digits: Vec<i16> = (0..n).map(|k| rd(8 + 2 * k)).collect();
    Numeric::from_nbase(weight, sign, dscale, &digits).ok()
}

/// pg_server_to_client()
fn client_bytes(s: String) -> Result<Vec<u8>, PgWireError> {
    if !encoding::client_differs() {
        return Ok(s.into_bytes());
    }
    encoding::to_client(&s).map(|b| b.into_owned()).map_err(user_error)
}

fn encode_row(encoder: &mut DataRowEncoder, fields: &[FieldInfo], row: &[Datum]) -> PgWireResult<DataRow> {
    let differs = encoding::client_differs();
    for (i, d) in row.iter().enumerate() {
        let f = &fields[i];
        let ty = f.datatype().clone();
        let opts = f.format_options().clone();
        if f.format() == FieldFormat::Text {
            // use rustyelephant's own output functions for exact PostgreSQL text output
            // (arrays go out as raw bytes: pgwire would quote them again)
            if let Datum::Array(_) = d {
                encoder.encode_field_with_type_and_format(&RawWire(client_bytes(d.to_text().unwrap_or_default())?), &ty, FieldFormat::Text, &opts)?;
            } else if differs {
                encoder.encode_field_with_type_and_format(&d.to_text().map(client_bytes).transpose()?.map(RawWire), &ty, FieldFormat::Text, &opts)?;
            } else {
                encoder.encode_field_with_type_and_format(&d.to_text(), &ty, FieldFormat::Text, &opts)?;
            }
            continue;
        }
        match d {
            Datum::Null => encoder.encode_field_with_type_and_format(&None::<i32>, &ty, FieldFormat::Binary, &opts)?,
            Datum::Bool(v) => encoder.encode_field_with_type_and_format(v, &ty, FieldFormat::Binary, &opts)?,
            Datum::Int2(v) => encoder.encode_field_with_type_and_format(v, &ty, FieldFormat::Binary, &opts)?,
            Datum::Int4(v) => encoder.encode_field_with_type_and_format(v, &ty, FieldFormat::Binary, &opts)?,
            Datum::Int8(v) => encoder.encode_field_with_type_and_format(v, &ty, FieldFormat::Binary, &opts)?,
            Datum::Float4(v) => encoder.encode_field_with_type_and_format(v, &ty, FieldFormat::Binary, &opts)?,
            Datum::Float8(v) => encoder.encode_field_with_type_and_format(v, &ty, FieldFormat::Binary, &opts)?,
            Datum::Numeric(n) => encoder.encode_field_with_type_and_format(&NumericWire(n.clone()), &ty, FieldFormat::Binary, &opts)?,
            Datum::Text(v) if !differs => encoder.encode_field_with_type_and_format(v, &ty, FieldFormat::Binary, &opts)?,
            other => encoder.encode_field_with_type_and_format(&RawWire(datum_send(other).map_err(user_error)?.unwrap_or_default()), &ty, FieldFormat::Binary, &opts)?,
        }
    }
    Ok(encoder.take_row())
}

fn encode_rows(fields: Arc<Vec<FieldInfo>>, rows: Vec<Vec<Datum>>) -> PgWireResult<Vec<PgWireResult<DataRow>>> {
    let mut encoder = DataRowEncoder::new(fields.clone());
    rows.iter().map(|r| encode_row(&mut encoder, &fields, r).map(Ok)).collect()
}

// ----------------------------------------------------------------------
// Results on their way (printtup.c): the messages of a running statement go
// into the connection's buffer, past pgwire
// ----------------------------------------------------------------------

enum Begin {
    Rows(Arc<Vec<FieldInfo>>),
    Copy(usize),
}

/// The rows wait until there are so many bytes of them (the first ones of a
/// result until there are PQ_SEND_BUFFER_SIZE), or the result ends. Nothing
/// goes out before that: clients may count on hearing nothing from a query
/// string while one of its statements waits
const BATCH: usize = 1 << 15;
const FIRST: usize = 1 << 13;

struct ToClient {
    connection: Arc<Connection>,
    done: Arc<Mutex<Forwarded>>,
    format: Format,
    /// the simple protocol: a statement can have several results, and they
    /// are described
    simple: bool,
    encoder: Option<(Arc<Vec<FieldInfo>>, DataRowEncoder)>,
    begin: Option<(Notices, Begin)>,
    /// the messages of its rows or lines
    rows: BytesMut,
    count: usize,
    sent: bool,
    /// the statement is done: see DestReceiver::over()
    over: bool,
}

impl ToClient {
    fn new(sess: &ConnSession, done: Arc<Mutex<Forwarded>>, format: Format, simple: bool) -> ToClient {
        ToClient { connection: sess.connection.clone(), done, format, simple, encoder: None, begin: None, rows: BytesMut::new(), count: 0, sent: false, over: false }
    }

    fn reset(&mut self) {
        (self.encoder, self.begin, self.count, self.sent) = (None, None, 0, false);
        self.rows.clear();
    }

    /// A message into the connection's buffer
    fn put(&self, m: PgWireBackendMessage) -> Result<(), PgError> {
        self.connection.out.put(m)
    }

    fn put_notices(&self, notices: &Notices) -> Result<(), PgError> {
        notice_messages(notices).try_for_each(|m| self.put(m))
    }

    /// What there is of the result, into the connection's buffer
    fn flush(&mut self) -> Result<(), PgError> {
        if let Some((n, b)) = self.begin.take() {
            self.put_notices(&n)?;
            match b {
                Begin::Rows(fields) if self.simple => self.put(PgWireBackendMessage::RowDescription(RowDescription::new(fields.iter().map(FieldDescription::from).collect())))?,
                Begin::Rows(_) => {}
                Begin::Copy(n) => self.put(PgWireBackendMessage::CopyOutResponse(CopyOutResponse::new(0, n as i16, vec![0; n])))?,
            }
        }
        self.sent = true;
        self.connection.out.buffer().extend_from_slice(&self.rows);
        self.rows.clear();
        Ok(())
    }

    fn add(&mut self, m: PgWireBackendMessage) -> Result<(), PgError> {
        m.encode(&mut self.rows).map_err(|e| PgError::new("XX000", e.to_string()))?;
        self.count += 1;
        if self.rows.len() >= if self.sent { BATCH } else { FIRST } {
            self.flush()?;
            self.connection.out.send(!self.over)?;
        }
        Ok(())
    }

    /// EndCommand()
    fn end(&mut self, r: Result<ExecResult, PgError>, n: usize) -> Result<(), PgError> {
        let done = self.done.clone();
        let mut done = lock(&done);
        done.statements += 1;
        match r {
            Ok(r) => {
                self.put_notices(&r.notices)?;
                match &r.copy {
                    Some(CopyIo::In { columns }) => {
                        self.put(PgWireBackendMessage::CopyInResponse(CopyInResponse::new(0, *columns as i16, vec![0; *columns])))?;
                        done.copy_in = true;
                        return Ok(());
                    }
                    Some(CopyIo::Out { .. }) => self.put(PgWireBackendMessage::CopyDone(CopyDone::new()))?,
                    None => {}
                }
                done.rows = r.columns.is_some();
                done.txn = r.txn_event;
                // the number of rows is the last word of the tag, but
                // not of those that say something else (SHOW)
                let tag = match r.tag.rsplit_once(' ') {
                    Some((head, t)) if r.columns.is_some() && t.chars().all(|c| c.is_ascii_digit()) && !matches!(head.split(' ').next(), Some("INSERT")) => format!("{head} {n}"),
                    _ => r.tag,
                };
                self.put(PgWireBackendMessage::CommandComplete(CommandComplete::new(tag)))
            }
            Err(mut e) => {
                if let Some(x) = &mut e.extra {
                    self.put_notices(&std::mem::take(&mut x.notices))?;
                }
                done.error = Some(e);
                Ok(())
            }
        }
    }
}

impl DestReceiver for ToClient {
    fn startup(&mut self, columns: &[OutputColumn], notices: Notices) {
        self.reset();
        let fields = Arc::new(field_info(columns, &self.format));
        self.encoder = Some((fields.clone(), DataRowEncoder::new(fields.clone())));
        self.begin = Some((notices, Begin::Rows(fields)));
    }

    fn another(&mut self, columns: &[OutputColumn]) -> Result<bool, PgError> {
        if !self.simple {
            return Ok(false);
        }
        if self.begin.is_some() || !self.rows.is_empty() {
            self.flush()?;
        }
        self.startup(columns, vec![]);
        Ok(true)
    }

    fn receive(&mut self, row: Vec<Datum>) -> Result<(), PgError> {
        let (fields, encoder) = self.encoder.as_mut().expect("the result has begun");
        let row = encode_row(encoder, fields, &row).map_err(|e| match e {
            PgWireError::UserError(i) => PgError::new(if i.code == "22P05" { "22P05" } else { "XX000" }, i.message),
            e => PgError::new("XX000", e.to_string()),
        })?;
        self.add(PgWireBackendMessage::DataRow(row))
    }

    fn copy_startup(&mut self, columns: usize, notices: Notices) {
        self.reset();
        self.begin = Some((notices, Begin::Copy(columns)));
    }

    fn copy_line(&mut self, line: Vec<u8>) -> Result<(), PgError> {
        self.add(PgWireBackendMessage::CopyData(CopyData::new(line.into())))
    }

    fn sent(&self) -> bool {
        self.sent
    }

    fn over(&mut self) {
        self.over = true;
    }

    fn discard(&mut self) {
        self.reset();
    }

    fn complete(&mut self, r: Result<ExecResult, PgError>) {
        self.over = true;
        // (an error comes after the rows that were there before it)
        let left = self.begin.is_some() || !self.rows.is_empty();
        let r = if left { self.flush().and(r) } else { r };
        let n = self.count;
        self.reset();
        // (there is an error only without a client)
        let _ = self.end(r, n);
        self.over = false;
    }
}

/// A panic ends the statement, not the session
fn caught<T>(f: impl FnOnce() -> T) -> PgWireResult<T> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).map_err(|p| {
        let what = p.downcast_ref::<String>().map(String::as_str).or(p.downcast_ref::<&str>().copied()).unwrap_or("panic");
        user_error(PgError::new("XX000", format!("internal error: {what}")))
    })
}

/// What the client was told of its statements
#[derive(Default)]
struct Forwarded {
    statements: usize,
    /// the client sends the data of a COPY now
    copy_in: bool,
    /// the last statement gave rows
    rows: bool,
    txn: Option<TxnEvent>,
    error: Option<PgError>,
}

fn to_response(r: ExecResult, format: &Format, sess: &Arc<ConnSession>) -> PgWireResult<Response> {
    match r.copy {
        Some(CopyIo::In { columns }) => {
            return Ok(Response::CopyIn(CopyResponse::new(0, columns, stream::empty())));
        }
        Some(CopyIo::Out { columns, mut data }) => {
            // pgwire counts the messages for the tag: a header line goes out
            // with the first row
            let n: usize = r.tag.rsplit(' ').next().and_then(|x| x.parse().ok()).unwrap_or(data.len());
            if data.len() == n + 1 && n > 0 {
                let first = data.remove(0);
                data[0].splice(0..0, first);
            }
            let msgs: Vec<PgWireResult<CopyData>> = data.into_iter().map(|d| Ok(CopyData::new(bytes::Bytes::from(d)))).collect();
            return Ok(Response::CopyOut(CopyResponse::new(0, columns, stream::iter(msgs))));
        }
        None => {}
    }
    if let Some(cols) = r.columns {
        let fields = Arc::new(field_info(&cols, format));
        let mut qr = match r.stored {
            None => QueryResponse::new(fields.clone(), stream::iter(encode_rows(fields, r.rows)?)),
            // a portal that takes its rows from the disk
            Some(rows) => {
                let (sess, f) = (sess.clone(), fields.clone());
                let mut encoder = DataRowEncoder::new(fields.clone());
                let n = lock(&rows.0).len();
                QueryResponse::new(fields, stream::iter((0..n).map(move |i| {
                    sess.set_output_ctx();
                    let mut rows = lock(&rows.0);
                    encode_row(&mut encoder, &f, rows.get(i).map_err(user_error)?)
                })))
            }
        };
        // pgwire appends the row count itself ("SELECT" -> "SELECT 3")
        let tag = match r.tag.rsplit_once(' ') {
            Some((head, n)) if n.chars().all(|c| c.is_ascii_digit()) => head.to_string(),
            _ => r.tag.clone(),
        };
        qr.set_command_tag(&tag);
        return Ok(Response::Query(qr));
    }
    let tag = Tag::new(&r.tag);
    Ok(match r.txn_event {
        Some(TxnEvent::Begin) => Response::TransactionStart(tag),
        Some(TxnEvent::End) => Response::TransactionEnd(tag),
        None => Response::Execution(tag),
    })
}

/// Send the notices that came before an error
async fn reported<C>(client: &mut C, mut e: PgError) -> PgWireResult<PgWireError>
where
    C: Sink<PgWireBackendMessage> + Unpin + Send,
    PgWireError: From<<C as Sink<PgWireBackendMessage>>::Error>,
{
    if let Some(x) = &mut e.extra {
        send_notices(client, &std::mem::take(&mut x.notices)).await?;
    }
    Ok(user_error(e))
}

async fn send_notices<C>(client: &mut C, notices: &[(&'static str, String)]) -> PgWireResult<()>
where
    C: Sink<PgWireBackendMessage> + Unpin + Send,
    PgWireError: From<<C as Sink<PgWireBackendMessage>>::Error>,
{
    for m in notice_messages(notices) {
        client.feed(m).await?;
    }
    Ok(())
}

fn notice_messages(notices: &[(&'static str, String)]) -> impl Iterator<Item = PgWireBackendMessage> {
    notices.iter().map(|(severity, n)| {
        let code = match (*severity, n.contains("no transaction") || n.contains("transaction blocks")) {
            ("WARNING", true) => "25P01",
            ("WARNING", false) => "25001",
            _ => "00000",
        };
        // message, and maybe its detail, hint, SQLSTATE, context and position
        let mut parts = n.split('\u{1}').map(str::to_string);
        let mut part = || parts.next().filter(|p| !p.is_empty());
        let mut info = ErrorInfo::new(severity.to_string(), code.to_string(), part().unwrap_or_default());
        info.detail = part();
        info.hint = part();
        if let Some(c) = part() {
            info.code = c;
        }
        info.where_context = part();
        info.position = part();
        PgWireBackendMessage::NoticeResponse(NoticeResponse::from(info))
    })
}

// ----------------------------------------------------------------------
// Simple Query protocol
// ----------------------------------------------------------------------

fn wire_status(s: TxnStatus) -> TransactionStatus {
    match s {
        TxnStatus::Idle => TransactionStatus::Idle,
        TxnStatus::InBlock => TransactionStatus::Transaction,
        TxnStatus::Failed => TransactionStatus::Error,
    }
}

impl Backend {
    /// The end of a query string, or a COPY in it whose data comes now
    async fn query_over<C>(&self, client: &mut C, sess: &Arc<ConnSession>, result: &Arc<Mutex<Forwarded>>, status: TxnStatus) -> PgWireResult<()>
    where
        C: ClientInfo + Sink<PgWireBackendMessage> + Unpin + Send + Sync,
        C::Error: Debug,
        PgWireError: From<<C as Sink<PgWireBackendMessage>>::Error>,
    {
        let done = std::mem::take(&mut *lock(result));
        if let Some(e) = done.error {
            client.feed(PgWireBackendMessage::ErrorResponse(to_wire_error(e).into())).await?;
        } else if done.statements == 0 {
            // a query string with no statements (only comments or semicolons)
            client.feed(PgWireBackendMessage::EmptyQueryResponse(EmptyQueryResponse::new())).await?;
        }
        client.set_transaction_status(wire_status(status));
        if done.copy_in {
            client.set_state(PgWireConnectionState::CopyInProgress(false));
            return Ok(());
        }
        client.set_state(PgWireConnectionState::ReadyForQuery);
        let idle = matches!(status, TxnStatus::Idle);
        if idle {
            self.send_notifications(client, sess).await?;
        }
        send_ready_for_query(client, wire_status(status)).await?;
        if idle {
            sess.idle();
        }
        Ok(())
    }

    /// CopyDone in the Simple Query protocol: COPY loads the data, and what
    /// comes after it in the query string runs
    pub async fn copy_done<C>(&self, client: &mut C) -> PgWireResult<()>
    where
        C: ClientInfo + Sink<PgWireBackendMessage> + Unpin + Send + Sync,
        C::Error: Debug,
        PgWireError: From<<C as Sink<PgWireBackendMessage>>::Error>,
    {
        let sess = self.session_for_statement(client);
        client.set_state(PgWireConnectionState::QueryInProgress);
        let result = Arc::new(Mutex::new(Forwarded::default()));
        client.flush().await?;
        let ran = caught(|| {
            let mut s = lock(&sess.session);
            s.dest = Some(std::cell::RefCell::new(Box::new(ToClient::new(&sess, result.clone(), Format::UnifiedText, true))));
            s.copy_in_go_on()
        });
        let status = {
            let mut s = lock(&sess.session);
            s.dest = None;
            s.transaction_status()
        };
        sess.alive().await;
        ran?;
        self.query_over(client, &sess, &result, status).await
    }
}

#[async_trait]
impl SimpleQueryHandler for Backend {
    /// The statements run one after the other, and the client gets what
    /// each has to say as soon as it does. The state of the transaction is
    /// known at the end.
    async fn on_query<C>(&self, client: &mut C, query: Query) -> PgWireResult<()>
    where
        C: ClientInfo + ClientPortalStore + Sink<PgWireBackendMessage> + Unpin + Send + Sync,
        C::PortalStore: PortalStore,
        C::Error: Debug,
        PgWireError: From<<C as Sink<PgWireBackendMessage>>::Error>,
    {
        if !matches!(client.state(), PgWireConnectionState::ReadyForQuery) {
            return Err(PgWireError::NotReadyForQuery);
        }
        let sess = self.session_for_statement(client);
        sess.alive().await;
        client.set_state(PgWireConnectionState::QueryInProgress);
        let result = Arc::new(Mutex::new(Forwarded::default()));
        client.flush().await?;
        let ran = caught(|| {
            let mut s = lock(&sess.session);
            s.dest = Some(std::cell::RefCell::new(Box::new(ToClient::new(&sess, result.clone(), Format::UnifiedText, true))));
            s.execute_sql(&query.query)
        });
        let status = {
            let mut s = lock(&sess.session);
            s.dest = None;
            s.transaction_status()
        };
        sess.alive().await;
        ran?;
        self.query_over(client, &sess, &result, status).await
    }

    async fn do_query<C>(&self, _client: &mut C, _query: &str) -> PgWireResult<Vec<Response>>
    where
        C: ClientInfo + ClientPortalStore + Sink<PgWireBackendMessage> + Unpin + Send + Sync,
        C::PortalStore: PortalStore,
        C::Error: Debug,
        PgWireError: From<<C as Sink<PgWireBackendMessage>>::Error>,
    {
        unreachable!("on_query() does it all")
    }
}

// ----------------------------------------------------------------------
// Extended Query protocol (Parse / Bind / Describe / Execute)
// ----------------------------------------------------------------------

struct OxideQueryParser;

/// The name of a statement or portal as the client gave it
fn own_name(n: &str) -> &str {
    if n == pgwire::api::DEFAULT_NAME { "" } else { n }
}

/// A statement with the text it was parsed from
#[derive(Debug, Clone)]
struct Parsed {
    stmt: Arc<Kept>,
    text: Arc<str>,
}

#[async_trait]
impl QueryParser for OxideQueryParser {
    type Statement = Parsed;

    async fn parse_sql<C>(&self, _client: &C, sql: &str, _types: &[Option<Type>]) -> PgWireResult<Option<Parsed>>
    where
        C: ClientInfo + Unpin + Send + Sync,
    {
        Ok(Session::parse_one(sql).map_err(user_error)?.map(|stmt| Parsed { stmt: Kept::new(stmt), text: sql.into() }))
    }

    fn get_parameter_types(&self, _stmt: &Parsed) -> PgWireResult<Vec<Type>> {
        Ok(vec![])
    }

    fn get_result_schema(&self, _stmt: &Parsed, _format: Option<&Format>) -> PgWireResult<Vec<FieldInfo>> {
        Ok(vec![])
    }
}

type Ready = (Arc<ConnSession>, Arc<Kept>, Vec<Datum>, Vec<Option<DataType>>);

impl Backend {
    /// The statement of a portal with its parameters, ready to run
    async fn bound<C>(&self, client: &mut C, portal: &Portal<Parsed>) -> PgWireResult<Ready>
    where
        C: ClientInfo + Sink<PgWireBackendMessage> + Unpin + Send,
        PgWireError: From<<C as Sink<PgWireBackendMessage>>::Error>,
    {
        let sess = self.session_for_statement(client);
        sess.alive().await;
        let Parsed { stmt, text } = portal.statement.statement.clone();
        let (name, id) = (own_name(&portal.name).to_string(), own_name(&portal.statement.id).to_string());
        let hints: Vec<Option<DataType>> = portal.statement.parameter_types.iter().map(hint_from_type).collect();
        let described = caught(|| {
            let mut s = lock(&sess.session);
            s.begin_query(&text, Some(&name));
            s.client_runs(&id);
            s.describe_source(&stmt, &hints)
        });
        let types = match described? {
            Ok((t, _)) => t,
            // an Err (not Response::Error) makes pgwire discard the
            // messages up to the next Sync, as PostgreSQL does
            Err(e) => return Err(reported(client, e).await?),
        };
        sess.set_output_ctx();
        let params = decode_params(portal, &types)?;
        Ok((sess, stmt, params, types.into_iter().map(Some).collect()))
    }
}

/// Decode bound parameter values according to the resolved parameter types.
fn decode_params(portal: &Portal<Parsed>, types: &[DataType]) -> PgWireResult<Vec<Datum>> {
    let mut out = Vec::with_capacity(portal.parameter_len());
    // pg_client_to_server(): all text
    let readable = |(i, v): (usize, &Option<bytes::Bytes>)| -> PgResult<Option<bytes::Bytes>> {
        let Some(v) = v else { return Ok(None) };
        let text = portal.parameter_format.format_for(i) == FieldFormat::Text || types.get(i).is_none_or(|t| t.is_string() || rustyelephant_core::pgtype::is_users(t));
        if !text || (v.is_ascii() && !v.contains(&0)) {
            return Ok(Some(v.clone()));
        }
        encoding::from_client(v).map(|s| Some(s.into_owned().into()))
    };
    let values = portal.parameters.iter().enumerate().map(readable).collect::<PgResult<Vec<_>>>().map_err(user_error)?;
    let string = |i: usize| values[i].as_ref().map(|b| String::from_utf8_lossy(b).into_owned());
    for i in 0..portal.parameter_len() {
        let dt = types.get(i).cloned().unwrap_or(DataType::Text);
        let ty = pg_type(&dt);
        let d = match dt {
            DataType::Bool => portal.parameter::<bool>(i, &ty)?.map(Datum::Bool),
            DataType::Int2 => portal.parameter::<i16>(i, &ty)?.map(Datum::Int2),
            DataType::Int4 => portal.parameter::<i32>(i, &ty)?.map(Datum::Int4),
            DataType::Int8 => portal.parameter::<i64>(i, &ty)?.map(Datum::Int8),
            DataType::Float4 => portal.parameter::<f32>(i, &ty)?.map(Datum::Float4),
            DataType::Float8 => portal.parameter::<f64>(i, &ty)?.map(Datum::Float8),
            DataType::Date | DataType::Time(_) | DataType::TimeTz(_) | DataType::Timestamp(_) | DataType::TimestampTz(_) | DataType::Interval
                if portal.parameter_format.format_for(i) == FieldFormat::Binary =>
            {
                match values[i].clone() {
                    None => None,
                    Some(b) => Some(datetime_recv(&dt, &b).ok_or_else(|| user_error(PgError::new("22P03", "invalid binary date/time parameter")))?),
                }
            }
            DataType::Oid if portal.parameter_format.format_for(i) == FieldFormat::Binary => portal.parameter::<u32>(i, &ty)?.map(Datum::Oid),
            DataType::Json | DataType::Jsonb | DataType::JsonPath => {
                let binary = portal.parameter_format.format_for(i) == FieldFormat::Binary;
                match values[i].clone() {
                    None => None,
                    Some(b) => Some(json_recv(&b, &dt, binary).map_err(user_error)?),
                }
            }
            DataType::Geo(g) => {
                let binary = portal.parameter_format.format_for(i) == FieldFormat::Binary;
                match values[i].clone() {
                    None => None,
                    Some(b) if binary => Some(rustyelephant_core::adt::geo::datum(rustyelephant_core::adt::geo::recv(g, &b).map_err(user_error)?)),
                    Some(b) => {
                        let s = String::from_utf8_lossy(&b);
                        Some(rustyelephant_core::types::datum_from_text(&s, &dt).map_err(user_error)?)
                    }
                }
            }
            DataType::TsVector | DataType::TsQuery if portal.parameter_format.format_for(i) == FieldFormat::Binary => match values[i].clone() {
                None => None,
                Some(b) => Some(text_search_recv(&dt, &b).map_err(user_error)?),
            },
            DataType::Basic(t) if portal.parameter_format.format_for(i) == FieldFormat::Binary => match values[i].clone() {
                None => None,
                Some(b) => Some(rustyelephant_core::adt::basic::recv(t, &b).map_err(user_error)?),
            },
            // bytearecv: the bytes themselves
            DataType::Bytea if portal.parameter_format.format_for(i) == FieldFormat::Binary => {
                values[i].clone().map(|b| rustyelephant_core::adt::bytea::datum(b.to_vec()))
            }
            DataType::Bytea => match values[i].clone() {
                None => None,
                Some(b) => {
                    let s = String::from_utf8_lossy(&b);
                    Some(rustyelephant_core::adt::bytea::datum(rustyelephant_core::adt::bytea::byteain(&s).map_err(user_error)?))
                }
            },
            DataType::Array(ref e) if portal.parameter_format.format_for(i) == FieldFormat::Binary => {
                match values[i].clone() {
                    None => None,
                    Some(b) => Some(array_recv(e, &b).ok_or_else(|| user_error(PgError::new("22P03", "invalid binary array parameter")))?),
                }
            }
            DataType::Numeric(_) if portal.parameter_format.format_for(i) == FieldFormat::Binary => {
                match values[i].clone() {
                    None => None,
                    Some(b) => Some(Datum::Numeric(numeric_recv(&b).ok_or_else(|| {
                        user_error(PgError::new("22P03", "invalid binary numeric parameter"))
                    })?)),
                }
            }
            DataType::Range(o) | DataType::Multirange(o) if o < rustyelephant_core::pgcat::FIRST_NORMAL_OID => {
                let binary = portal.parameter_format.format_for(i) == FieldFormat::Binary;
                match values[i].clone() {
                    None => None,
                    Some(b) if binary => Some(range_recv(&dt, &b).map_err(user_error)?),
                    Some(b) => {
                        let s = String::from_utf8_lossy(&b);
                        Some(rustyelephant_core::types::datum_from_text(&s, &dt).map_err(user_error)?)
                    }
                }
            }
            // the session knows them
            ref t if rustyelephant_core::pgtype::is_users(t) => string(i).map(Datum::Text),
            _ => string(i).map(|s| {
                rustyelephant_core::types::datum_from_text(&s, &dt).unwrap_or(Datum::Text(s))
            }),
        };
        out.push(d.unwrap_or(Datum::Null));
    }
    Ok(out)
}

#[async_trait]
impl ExtendedQueryHandler for Backend {
    type Statement = Parsed;
    type QueryParser = OxideQueryParser;

    fn query_parser(&self) -> Arc<Self::QueryParser> {
        self.parser.clone()
    }

    /// Parse: pg_prepared_statements and EXECUTE know the statement, too
    async fn on_parse<C>(&self, client: &mut C, message: Parse) -> PgWireResult<()>
    where
        C: ClientInfo + ClientPortalStore + Sink<PgWireBackendMessage> + Unpin + Send + Sync,
        C::PortalStore: PortalStore<Statement = Self::Statement>,
        C::Error: Debug,
        PgWireError: From<<C as Sink<PgWireBackendMessage>>::Error>,
    {
        let name = message.name.clone().unwrap_or_else(|| pgwire::api::DEFAULT_NAME.to_owned());
        if !own_name(&name).is_empty() && lock(&self.session(client).session).is_prepared(&name) {
            return Err(user_error(PgError::new("42P05", format!("prepared statement \"{name}\" already exists"))));
        }
        match StoredStatement::parse(client, &message, self.parser.clone()).await? {
            Some(stmt) => {
                if !own_name(&name).is_empty() {
                    let hints: Vec<Option<DataType>> = stmt.parameter_types.iter().map(hint_from_type).collect();
                    let (sess, p) = (self.session(client), &stmt.statement);
                    // (what is wrong with it is said when it is described or
                    // bound)
                    let _ = caught(|| lock(&sess.session).client_prepared(&name, &p.stmt, &hints, &p.text));
                }
                client.portal_store().put_statement(Arc::new(stmt));
            }
            None => client.portal_store().put_empty_statement(&name),
        }
        client.send(PgWireBackendMessage::ParseComplete(ParseComplete::new())).await?;
        Ok(())
    }

    /// Describe: a cursor that DECLARE made is not in the store
    async fn on_describe<C>(&self, client: &mut C, message: Describe) -> PgWireResult<()>
    where
        C: ClientInfo + ClientPortalStore + Sink<PgWireBackendMessage> + Unpin + Send + Sync,
        C::PortalStore: PortalStore<Statement = Self::Statement>,
        C::Error: Debug,
        PgWireError: From<<C as Sink<PgWireBackendMessage>>::Error>,
    {
        if message.target_type == TARGET_TYPE_BYTE_PORTAL
            && let Some(name) = message.name.as_deref().filter(|n| !n.is_empty())
            && client.portal_store().get_portal(name).is_none()
        {
            let columns = lock(&self.session(client).session).cursor_columns(name);
            if let Some(c) = columns {
                return send_describe_response(client, &DescribePortalResponse::new(field_info(&c, &Format::UnifiedText))).await;
            }
        }
        self._on_describe(client, message).await
    }

    async fn on_close<C>(&self, client: &mut C, message: Close) -> PgWireResult<()>
    where
        C: ClientInfo + ClientPortalStore + Sink<PgWireBackendMessage> + Unpin + Send + Sync,
        C::PortalStore: PortalStore<Statement = Self::Statement>,
        C::Error: Debug,
        PgWireError: From<<C as Sink<PgWireBackendMessage>>::Error>,
    {
        let name = message.name.as_deref().unwrap_or(pgwire::api::DEFAULT_NAME);
        if message.target_type == TARGET_TYPE_BYTE_STATEMENT {
            client.portal_store().rm_statement(name);
            lock(&self.session(client).session).client_closed(name);
        } else {
            client.portal_store().rm_portal(name);
        }
        client.send(PgWireBackendMessage::CloseComplete(CloseComplete::new())).await?;
        Ok(())
    }

    /// An Execute that wants all rows sends them as they come. One that
    /// wants some of them (which suspends the portal) goes through pgwire,
    /// and its rows wait in the portal.
    async fn on_execute<C>(&self, client: &mut C, message: Execute) -> PgWireResult<()>
    where
        C: ClientInfo + ClientPortalStore + Sink<PgWireBackendMessage> + Unpin + Send + Sync,
        C::PortalStore: PortalStore<Statement = Self::Statement>,
        C::Error: Debug,
        PgWireError: From<<C as Sink<PgWireBackendMessage>>::Error>,
    {
        let name = message.name.as_deref().unwrap_or(pgwire::api::DEFAULT_NAME);
        let portal = match client.portal_store().get_portal(name) {
            Some(Entry::Value(p)) if message.max_rows == 0 && matches!(client.state(), PgWireConnectionState::ReadyForQuery) => p,
            _ => return self._on_execute(client, message).await,
        };
        let state = portal.state();
        if !matches!(*state.lock().await, PortalExecutionState::Initial) {
            return self._on_execute(client, message).await;
        }
        client.set_state(PgWireConnectionState::QueryInProgress);
        let (sess, stmt, params, hints) = self.bound(client, &portal).await?;
        let result = Arc::new(Mutex::new(Forwarded::default()));
        let to = ToClient::new(&sess, result.clone(), portal.result_column_format.clone(), false);
        client.flush().await?;
        let ran = caught(|| {
            let mut s = lock(&sess.session);
            // the statements up to the next Sync share an implicit block
            s.begin_pipeline();
            s.dest = Some(std::cell::RefCell::new(Box::new(to)));
            let r = s.execute_source(&stmt, &params, &hints);
            s.dest.take().expect("it was put there").into_inner().complete(r);
        });
        if ran.is_err() {
            lock(&sess.session).dest = None;
        }
        sess.alive().await;
        ran?;
        let done = std::mem::take(&mut *lock(&result));
        if let Some(e) = done.error {
            // an Err makes pgwire discard the messages up to the next Sync,
            // as PostgreSQL does
            return Err(user_error(e));
        }
        if done.copy_in {
            client.set_state(PgWireConnectionState::CopyInProgress(true));
            return Ok(());
        }
        if done.rows {
            *state.lock().await = PortalExecutionState::Finished;
        }
        let mut status = client.transaction_status();
        match done.txn {
            Some(TxnEvent::Begin) => status = status.to_in_transaction_state(),
            Some(TxnEvent::End) => {
                status = status.to_idle_state();
                client.portal_store().rm_portal(pgwire::api::DEFAULT_NAME);
            }
            None => {}
        }
        client.set_transaction_status(status);
        client.set_state(PgWireConnectionState::ReadyForQuery);
        Ok(())
    }

    async fn do_query<C>(&self, client: &mut C, portal: &Portal<Parsed>, _max_rows: usize) -> PgWireResult<Response>
    where
        C: ClientInfo + ClientPortalStore + Sink<PgWireBackendMessage> + Unpin + Send + Sync,
        C::PortalStore: PortalStore<Statement = Self::Statement>,
        C::Error: Debug,
        PgWireError: From<<C as Sink<PgWireBackendMessage>>::Error>,
    {
        let (sess, stmt, params, hints) = self.bound(client, portal).await?;
        let result = caught(|| {
            let mut s = lock(&sess.session);
            s.begin_pipeline();
            s.execute_source(&stmt, &params, &hints)
        })?;
        sess.alive().await;
        match result {
            Ok(r) => {
                send_notices(client, &r.notices).await?;
                sess.set_output_ctx();
                to_response(r, &portal.result_column_format, &sess)
            }
            Err(e) => Err(reported(client, e).await?),
        }
    }

    /// Sync ends the pipeline's implicit transaction block: commit it (or
    /// roll it back after an error), report a failure at commit (deferred
    /// constraints), then ReadyForQuery.
    async fn on_sync<C>(&self, client: &mut C, _message: pgwire::messages::extendedquery::Sync) -> PgWireResult<()>
    where
        C: ClientInfo + ClientPortalStore + Sink<PgWireBackendMessage> + Unpin + Send + Sync,
        C::PortalStore: PortalStore<Statement = Self::Statement>,
        C::Error: Debug,
        PgWireError: From<<C as Sink<PgWireBackendMessage>>::Error>,
    {
        let sess = self.session(client);
        sess.alive().await;
        let (r, notices, status) = caught(|| {
            let mut s = lock(&sess.session);
            let r = s.sync();
            s.end_query();
            (r, s.take_notices(), s.transaction_status())
        })?;
        send_notices(client, &notices).await?;
        if let Err(mut e) = r {
            if let Some(x) = &mut e.extra {
                send_notices(client, &std::mem::take(&mut x.notices)).await?;
            }
            client.send(PgWireBackendMessage::ErrorResponse(to_wire_error(e).into())).await?;
        }
        client.portal_store().rm_portal(pgwire::api::DEFAULT_NAME);
        client.set_transaction_status(wire_status(status));
        let idle = matches!(status, TxnStatus::Idle);
        if idle {
            self.send_notifications(client, &sess).await?;
        }
        client
            .send(PgWireBackendMessage::ReadyForQuery(pgwire::messages::response::ReadyForQuery::new(client.transaction_status())))
            .await?;
        client.flush().await?;
        if idle {
            sess.idle();
        }
        Ok(())
    }

    async fn do_describe_statement<C>(&self, client: &mut C, stmt: &StoredStatement<Parsed>) -> PgWireResult<DescribeStatementResponse>
    where
        C: ClientInfo + ClientPortalStore + Sink<PgWireBackendMessage> + Unpin + Send + Sync,
        C::PortalStore: PortalStore<Statement = Self::Statement>,
        C::Error: Debug,
        PgWireError: From<<C as Sink<PgWireBackendMessage>>::Error>,
    {
        let sess = self.session(client);
        let hints: Vec<Option<DataType>> = stmt.parameter_types.iter().map(hint_from_type).collect();
        let (params, cols) = lock(&sess.session).describe_source(&stmt.statement.stmt, &hints).map_err(user_error)?;
        let fields = cols.map(|c| field_info(&c, &Format::UnifiedText)).unwrap_or_default();
        Ok(DescribeStatementResponse::new(params.iter().map(pg_type).collect(), fields))
    }

    async fn do_describe_portal<C>(&self, client: &mut C, portal: &Portal<Parsed>) -> PgWireResult<DescribePortalResponse>
    where
        C: ClientInfo + ClientPortalStore + Sink<PgWireBackendMessage> + Unpin + Send + Sync,
        C::PortalStore: PortalStore<Statement = Self::Statement>,
        C::Error: Debug,
        PgWireError: From<<C as Sink<PgWireBackendMessage>>::Error>,
    {
        let sess = self.session(client);
        let hints: Vec<Option<DataType>> = portal.statement.parameter_types.iter().map(hint_from_type).collect();
        let (_, cols) = lock(&sess.session).describe_source(&portal.statement.statement.stmt, &hints).map_err(user_error)?;
        let fields = cols.map(|c| field_info(&c, &portal.result_column_format)).unwrap_or_default();
        Ok(DescribePortalResponse::new(fields))
    }
}

// ----------------------------------------------------------------------
// COPY FROM STDIN: the client's CopyData / CopyDone / CopyFail
// ----------------------------------------------------------------------

#[async_trait]
impl CopyHandler for Backend {
    async fn on_copy_data<C>(&self, client: &mut C, copy_data: CopyData) -> PgWireResult<()>
    where
        C: ClientInfo + Sink<PgWireBackendMessage> + Unpin + Send + Sync,
        C::Error: Debug,
        PgWireError: From<<C as Sink<PgWireBackendMessage>>::Error>,
    {
        let sess = self.session(client);
        lock(&sess.session).copy_in_data(&copy_data.data);
        Ok(())
    }

    async fn on_copy_done<C>(&self, client: &mut C, _done: CopyDone) -> PgWireResult<()>
    where
        C: ClientInfo + Sink<PgWireBackendMessage> + Unpin + Send + Sync,
        C::Error: Debug,
        PgWireError: From<<C as Sink<PgWireBackendMessage>>::Error>,
    {
        let sess = self.session_for_statement(client);
        let (result, status) = caught(|| {
            let mut s = lock(&sess.session);
            (s.copy_in_done(), s.transaction_status())
        })?;
        sess.alive().await;
        // (after the extended protocol's, there is a Sync)
        let idle = matches!(status, TxnStatus::Idle) && matches!(client.state(), PgWireConnectionState::CopyInProgress(false));
        match result {
            Ok(r) => {
                send_notices(client, &r.notices).await?;
                let tag = Tag::new(&r.tag);
                client.feed(PgWireBackendMessage::CommandComplete(tag.into())).await?;
                if idle {
                    self.send_notifications(client, &sess).await?;
                }
                client.flush().await?;
                if idle {
                    sess.nearly_idle();
                }
                Ok(())
            }
            Err(e) => {
                let e = reported(client, e).await?;
                if idle {
                    sess.nearly_idle();
                }
                Err(e)
            }
        }
    }

    async fn on_copy_fail<C>(&self, client: &mut C, fail: CopyFail) -> PgWireError
    where
        C: ClientInfo + Sink<PgWireBackendMessage> + Unpin + Send + Sync,
        C::Error: Debug,
        PgWireError: From<<C as Sink<PgWireBackendMessage>>::Error>,
    {
        let sess = self.session(client);
        let (e, status) = {
            let mut s = lock(&sess.session);
            let e = s.copy_in_fail(&fail.message);
            // (an implicit block ends with the query string)
            if matches!(client.state(), PgWireConnectionState::CopyInProgress(false)) {
                let _ = s.sync();
            }
            (e, s.transaction_status())
        };
        if matches!(status, TxnStatus::Idle) && matches!(client.state(), PgWireConnectionState::CopyInProgress(false)) {
            sess.nearly_idle();
        }
        PgWireError::UserError(Box::new(to_wire_error(e)))
    }
}

struct Args {
    host: String,
    port: u16,
    data: Option<std::path::PathBuf>,
    checkpoint_secs: u64,
    max_pages: usize,
    timezone: String,
    /// the name of the first superuser, when the data directory is made
    superuser: Option<String>,
    /// the name of the database: there is one
    database: String,
    /// bytes the whole process and one statement may use
    max_memory: usize,
    statement_memory: Option<usize>,
}

#[global_allocator]
static ALLOC: rustyelephant_core::memory::CountingAlloc = rustyelephant_core::memory::CountingAlloc;

/// 60% of the memory of the machine or the container: malloc needs up to a
/// third more than what is counted, and the kernel wants some too
fn default_max_memory() -> usize {
    let read = |f: &str| std::fs::read_to_string(f).unwrap_or_default();
    let machine = rustyelephant_core::platform::machine_memory();
    // cgroup v2, v1; "max" or a huge number without a limit
    let container = ["/sys/fs/cgroup/memory.max", "/sys/fs/cgroup/memory/memory.limit_in_bytes"].iter().find_map(|f| read(f).trim().parse::<usize>().ok());
    machine.into_iter().chain(container).min().unwrap_or(4 << 30) / 10 * 6
}

/// Default TimeZone: TZ, /etc/timezone, or UTC (initdb picks the system zone).
fn system_timezone() -> String {
    if let Ok(tz) = std::env::var("TZ") {
        if !tz.is_empty() {
            return tz.trim_start_matches(':').to_string();
        }
    }
    if let Ok(s) = std::fs::read_to_string("/etc/timezone") {
        let s = s.trim();
        if !s.is_empty() {
            return s.to_string();
        }
    }
    if let Ok(p) = std::fs::read_link("/etc/localtime") {
        let p = p.to_string_lossy().to_string();
        if let Some(i) = p.find("zoneinfo/") {
            return p[i + 9..].to_string();
        }
    }
    "UTC".into()
}

fn parse_args() -> Args {
    let mut a = Args { host: "127.0.0.1".into(), port: 5432, data: Some("data".into()), checkpoint_secs: 60, max_pages: 65536, timezone: system_timezone(), superuser: None, database: "postgres".into(), max_memory: default_max_memory(), statement_memory: None };
    let mut args = std::env::args().skip(1);
    while let Some(x) = args.next() {
        let mut val = |name: &str| args.next().unwrap_or_else(|| {
            eprintln!("missing value for {name}");
            std::process::exit(2)
        });
        match x.as_str() {
            "-h" | "--host" => a.host = val("--host"),
            "-p" | "--port" => a.port = val("--port").parse().expect("invalid --port"),
            "-D" | "--data" => a.data = Some(val("--data").into()),
            "--in-memory" => a.data = None,
            "--checkpoint-timeout" => a.checkpoint_secs = val("--checkpoint-timeout").parse().expect("seconds"),
            "--max-pages" => a.max_pages = val("--max-pages").parse().expect("page count"),
            "--timezone" => a.timezone = val("--timezone"),
            "-c" => {
                let o = val("-c");
                match o.split_once('=') {
                    Some((n, v)) if n.trim().eq_ignore_ascii_case("timezone") => a.timezone = v.to_string(),
                    _ => {
                        if let Err(e) = rustyelephant_core::guc::server_option(&o) {
                            eprintln!("{}", e.message);
                            std::process::exit(2);
                        }
                    }
                }
            }
            "-d" | "--database" => a.database = val("--database"),
            "-U" | "--superuser" => a.superuser = Some(val("--superuser")),
            "--max-memory" => a.max_memory = val("--max-memory").parse::<usize>().expect("megabytes") << 20,
            "--statement-memory" => a.statement_memory = Some(val("--statement-memory").parse::<usize>().expect("megabytes") << 20),
            "--help" => {
                println!(
                    "usage: rustyelephant-server [-h HOST] [-p PORT] [-D DATADIR | --in-memory]\n\
                     \x20                           [--checkpoint-timeout SECS] [--max-pages N] [--timezone ZONE]\n\
                     \x20                           [--max-memory MB] [--statement-memory MB] [-U SUPERUSER] [-d DATABASE]\n\
                     \x20                           [-c NAME=VALUE]..."
                );
                std::process::exit(0);
            }
            other => {
                eprintln!("unknown argument: {other}");
                std::process::exit(2);
            }
        }
    }
    a
}

fn main() {
    // (sessions have threads of their own, with room for nested statements)
    rustyelephant_core::stack::set_stack_size(rustyelephant_core::stack::SESSION_STACK);
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime")
        // the listener too: a task on the main thread has its small stack
        .block_on(async { tokio::spawn(serve()).await.expect("server task") })
}

/// Until the session was terminated and no statement runs that would tell
/// the client itself
async fn terminated(c: &Connection) {
    c.over.notified().await;
    loop {
        // (a statement that is about to start gets the lock first)
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        let sess = lock(&c.session).as_ref().and_then(std::sync::Weak::upgrade);
        let idle = sess.is_none_or(|s| s.session.try_lock().is_ok());
        if idle {
            return;
        }
    }
}

/// wal_writer_delay
const WAL_WRITER_DELAY: std::time::Duration = std::time::Duration::from_millis(200);

/// The FATAL error for a client that did not ask anything
fn farewell(c: &Connection) {
    let (code, message) = c.out.interrupt.get().map_or(("57P01", rustyelephant_core::interrupt::TERMINATED), Interrupt::reason);
    fatal(c.out.socket(), code, message);
}

fn fatal(mut s: &std::net::TcpStream, code: &str, message: &str) {
    use std::io::Write;
    let mut b = Vec::new();
    for (k, v) in [(b'S', "FATAL"), (b'V', "FATAL"), (b'C', code), (b'M', message)] {
        b.push(k);
        b.extend_from_slice(v.as_bytes());
        b.push(0);
    }
    b.push(0);
    let mut m = vec![b'E'];
    m.extend_from_slice(&(b.len() as i32 + 4).to_be_bytes());
    m.extend(b);
    let _ = s.write_all(&m);
}

/// A client that comes while the server is shutting down
async fn refuse(mut socket: TcpStream) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let hello = async {
        // it may ask for encryption first, twice (SSLRequest, GSSENCRequest),
        // and takes the error only after an answer to that
        for _ in 0..3 {
            let len = socket.read_i32().await?;
            let mut rest = vec![0; (len - 4).clamp(0, 10_000) as usize];
            socket.read_exact(&mut rest).await?;
            if !matches!(rest[..], [4, 210, 22, 47 | 48]) {
                break;
            }
            socket.write_all(b"N").await?;
        }
        std::io::Result::Ok(())
    };
    let _ = tokio::time::timeout(std::time::Duration::from_secs(1), hello).await;
    if let Ok(s) = socket.into_std() {
        fatal(&s, "57P03", "the database system is shutting down");
    }
}

/// SIGINT, or the SIGTERM of a service manager
async fn told_to_stop() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let (Ok(mut int), Ok(mut term)) = (signal(SignalKind::interrupt()), signal(SignalKind::terminate())) {
            tokio::select! {
                _ = int.recv() => {}
                _ = term.recv() => {}
            }
            return;
        }
    }
    // Ctrl+C and Ctrl+Break, the window that is closed, and Windows' own end
    #[cfg(windows)]
    {
        use tokio::signal::windows::{ctrl_break, ctrl_c, ctrl_close, ctrl_shutdown};
        if let (Ok(mut c), Ok(mut brk), Ok(mut close), Ok(mut end)) = (ctrl_c(), ctrl_break(), ctrl_close(), ctrl_shutdown()) {
            tokio::select! {
                _ = c.recv() => {}
                _ = brk.recv() => {}
                _ = close.recv() => {}
                _ = end.recv() => {}
            }
            return;
        }
    }
    if tokio::signal::ctrl_c().await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// A fast shutdown: the sessions end, then a checkpoint and the statistics
/// are written
fn shut_down(db: &Arc<Database>) -> ! {
    eprintln!("LOG:  received fast shutdown request");
    if !rustyelephant_core::interrupt::shut_down(std::time::Duration::from_secs(10)) {
        eprintln!("LOG:  some sessions do not end: shutting down without them");
    }
    eprintln!("LOG:  shutting down");
    if let Err(e) = db.close() {
        eprintln!("LOG:  shutdown checkpoint failed: {}", e.message);
        std::process::exit(1);
    }
    eprintln!("LOG:  database system is shut down");
    std::process::exit(0)
}

async fn serve() {
    let args = parse_args();
    // (before the data is touched: another server may have the port)
    let addr = format!("{}:{}", args.host, args.port);
    let listener = TcpListener::bind(&addr).await.unwrap_or_else(|e| {
        eprintln!("could not bind {addr}: {e}");
        std::process::exit(1);
    });
    let rules = hba::Rules::read(args.data.as_deref()).unwrap_or_else(|e| {
        eprintln!("could not load {e}");
        std::process::exit(1);
    });
    let statement_memory = args.statement_memory.unwrap_or(args.max_memory / 2).min(args.max_memory);
    rustyelephant_core::memory::set_limits(statement_memory, args.max_memory);
    let opts = rustyelephant_core::storage::Options { max_pages: args.max_pages, ..Default::default() };
    let db = match Database::open(&args.database, args.data.as_deref(), opts) {
        Ok(db) => db,
        Err(e) => {
            eprintln!("could not open data directory: {}", e.message);
            std::process::exit(1);
        }
    };
    if let Some(name) = &args.superuser
        && let Err(e) = rustyelephant_core::roles::name_superuser(&db, name)
    {
        eprintln!("could not name the superuser: {}", e.message);
        let _ = db.close();
        std::process::exit(1);
    }
    match rustyelephant_core::datetime::zone_from_setting(&args.timezone) {
        Ok(tz) => *lock(&db.default_timezone) = tz.name().to_string(),
        Err(_) => eprintln!("unknown time zone \"{}\", using UTC", args.timezone),
    }
    let st = db.storage.stats();
    match &args.data {
        Some(d) => eprintln!("data directory {} (checkpoint {}, csn {})", d.display(), st.checkpoint, st.last_csn),
        None => eprintln!("in-memory mode: nothing is written to disk"),
    }
    let known = |name: &str, value: String| rustyelephant_core::guc::server_has(name, value, "command line");
    known("port", args.port.to_string());
    known("listen_addresses", args.host.clone());
    if let Some(d) = &args.data {
        let d = d.canonicalize().unwrap_or_else(|_| d.clone());
        known("data_directory", d.display().to_string());
        known("hba_file", d.join("pg_hba.conf").display().to_string());
    }
    let dir = args.data.clone();
    let _ = rustyelephant_core::sysfuncs::HBA_RULES.set(Box::new(move || hba::listing(dir.as_deref())));
    let backend = Arc::new(Backend { db: db.clone(), parser: Arc::new(OxideQueryParser), pid_gen: RandomPidSecretKeyGenerator::default(), interrupts: Default::default(), connections: Default::default(), dir: args.data.clone(), secret: rustyelephant_core::scram::random(), sessions: Default::default() });
    connection::watch(backend.connections.clone());

    rustyelephant_core::autovacuum::start(&db);

    // background checkpointer (like the checkpointer process)
    if args.data.is_some() {
        let db = db.clone();
        let every = std::time::Duration::from_secs(args.checkpoint_secs.max(1));
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(every);
            tick.tick().await;
            loop {
                tick.tick().await;
                let db = db.clone();
                if let Ok(Err(e)) = tokio::task::spawn_blocking(move || db.storage.checkpoint()).await {
                    eprintln!("checkpoint failed: {}", e.message);
                }
            }
        });
    }
    // the walwriter process: what was committed with synchronous_commit = off
    if args.data.is_some() {
        let db = db.clone();
        let run = move || {
            loop {
                std::thread::sleep(WAL_WRITER_DELAY);
                if let Err(e) = db.storage.sync_log() {
                    eprintln!("LOG:  {}", e.message);
                    // (the image of a checkpoint replaces that log)
                    if let Err(e) = db.storage.checkpoint() {
                        eprintln!("checkpoint failed: {}", e.message);
                        std::thread::sleep(std::time::Duration::from_secs(10));
                    }
                }
            }
        };
        let _ = std::thread::Builder::new().name("walwriter".into()).spawn(run);
    }
    // (a kill -9 is fine for the data, too: the WAL is replayed)
    {
        let db = db.clone();
        tokio::spawn(async move {
            told_to_stop().await;
            let _ = tokio::task::spawn_blocking(move || shut_down(&db)).await;
        });
    }

    eprintln!("rustyelephant listening on {addr}");
    if rules.trusts_all() {
        eprintln!("there is no pg_hba.conf: clients are trusted to be who they say they are");
    }
    eprintln!("memory limits: {} MB, {} MB per statement", args.max_memory >> 20, statement_memory >> 20);
    loop {
        let Ok((socket, addr)) = listener.accept().await else { continue };
        if rustyelephant_core::interrupt::shutting_down() {
            tokio::spawn(refuse(socket));
            continue;
        }
        if let Ok(s) = socket.into_std() {
            connection::start(s, addr, backend.clone());
        }
    }
}
