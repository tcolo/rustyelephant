//! rustyelephant server: speaks the PostgreSQL v3 wire protocol (via pgwire) and
//! runs queries on the rustyelephant-core engine. One `Session` per connection,
//! like one backend process per connection in PostgreSQL.

mod hba;

use std::collections::HashMap;
use std::fmt::Debug;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::{Sink, SinkExt, stream};
use tokio::net::{TcpListener, TcpStream};

use pgwire::api::auth::{
    DefaultServerParameterProvider, StartupHandler, finish_authentication, protocol_negotiation,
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
    ClientInfo, ClientPortalStore, METADATA_DATABASE, METADATA_USER, PgWireConnectionState, PgWireServerHandlers, PidSecretKeyGenerator,
    RandomPidSecretKeyGenerator, Type,
};
use pgwire::error::{ErrorInfo, PgWireError, PgWireResult};
use pgwire::messages::response::{NoticeResponse, TransactionStatus};
use pgwire::messages::simplequery::Query;
use pgwire::messages::{PgWireBackendMessage, PgWireFrontendMessage};
use pgwire::tokio::process_socket;

use bytes::{BufMut, BytesMut};
use pgwire::api::cancel::CancelHandler;
use pgwire::messages::cancel::CancelRequest;
use rustyelephant_core::adt::rangetypes::Bound;
use rustyelephant_core::ast::Statement;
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
use pgwire::messages::Message;
use pgwire::messages::response::{CommandComplete, EmptyQueryResponse, NotificationResponse};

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
    ending: Option<Ending>,
}

/// A message of the client is being answered
const BUSY: u8 = 0;
/// ReadyForQuery was sent, outside a transaction block
const IDLE: u8 = 1;
/// pgwire is about to send it
const NEARLY: u8 = 2;

impl Drop for ConnSession {
    fn drop(&mut self) {
        self.registry.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.key);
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
        if let Some(e) = &self.ending {
            e.3.notify_one();
        }
    }

    /// The same for a ReadyForQuery that pgwire sends when this handler is
    /// done
    fn nearly_idle(self: Arc<Self>) {
        use std::sync::atomic::Ordering::SeqCst;
        self.state.store(NEARLY, SeqCst);
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            if self.state.compare_exchange(NEARLY, IDLE, SeqCst, SeqCst).is_ok() {
                self.idle();
            }
        });
    }

    /// Text output depends on the session (TimeZone, bytea_output): set
    /// this thread's output context from it. Call it right before encoding
    /// results, after the last await, since a task can resume on another
    /// worker thread.
    fn set_output_ctx(&self) {
        let s = self.session.lock().unwrap_or_else(|e| e.into_inner());
        rustyelephant_core::datetime::set_ctx(s.datetime_ctx());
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
/// Set when the session is terminated, with the session itself; true: the
/// client was refused, and knows it
/// The last: there are messages of NOTIFY for the session
type Ending = Arc<(tokio::sync::Notify, Mutex<Option<std::sync::Weak<ConnSession>>>, std::sync::atomic::AtomicBool, tokio::sync::Notify)>;
type Connections = Arc<Mutex<HashMap<std::net::SocketAddr, Ending>>>;
type Interrupts = Arc<Mutex<HashMap<CancelKey, Interrupt>>>;

/// Runs both for a cancel request (psql's Ctrl-C) and, through
/// set_cancel_on_disconnect(), when the client of a running statement is gone
#[async_trait]
impl CancelHandler for Backend {
    async fn on_cancel_request(&self, r: CancelRequest) {
        if let Some(i) = self.interrupts.lock().unwrap_or_else(|e| e.into_inner()).get(&(r.pid, r.secret_key.to_bytes())) {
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
        let counted = self.sessions.lock().unwrap_or_else(|e| e.into_inner()).entry(user.to_string()).or_default().clone();
        let login = rustyelephant_core::roles::admit(&self.db, user, Arc::strong_count(&counted) - 1).map_err(fatal_error)?;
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
        self.interrupts.lock().unwrap_or_else(|e| e.into_inner()).insert(key.clone(), s.interrupt.clone());
        let ending = self.ending(client);
        if let Some(n) = ending.clone() {
            s.interrupt.on_termination(move || n.0.notify_one());
        }
        if let Some(n) = ending.clone() {
            self.db.storage.notifications.on_message(pid, move || n.3.notify_one());
        }
        let _backend = rustyelephant_core::interrupt::Backend::register(&s.interrupt, activity);
        let sess = ConnSession { _backend, _counted: counted, interrupt: s.interrupt.clone(), registry: self.interrupts.clone(), key, session: Mutex::new(s), state: Default::default(), ending: ending.clone() };
        client.session_extensions().insert(sess);
        let sess = self.session(client);
        if let Some(e) = ending {
            *e.1.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::downgrade(&sess));
        }
        Ok(sess)
    }

    fn ending<C: ClientInfo>(&self, client: &C) -> Option<Ending> {
        self.connections.lock().unwrap_or_else(|e| e.into_inner()).get(&client.socket_addr()).cloned()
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
    fn session_for_statement<C: ClientInfo>(&self, client: &mut C) -> Arc<ConnSession> {
        let s = self.session(client);
        s.interrupt.clear();
        client.set_cancel_on_disconnect(true);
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
        let mut params = DefaultServerParameterProvider::default();
        params.server_version = "19.0 (rustyelephant 0.1.0)".to_string();
        {
            let s = sess.session.lock().unwrap_or_else(|e| e.into_inner());
            let get = |n: &str| s.info.settings.get(n).cloned().unwrap_or_default();
            params.time_zone = get("timezone");
            params.date_style = get("datestyle");
            params.interval_style = get("intervalstyle");
            params.search_path = get("search_path");
            params.is_superuser = s.is_superuser();
        }
        params.session_authorization = Some(user);
        finish_authentication(client, &params).await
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
                // (a password is hashed thousands of times)
                let key = self.secret;
                let reply = tokio::task::spawn_blocking(move || p.0.lock().unwrap_or_else(|e| e.into_inner()).answer(m, &key))
                    .await
                    .map_err(|e| PgWireError::ApiError(Box::new(e)))??;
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
        let Some(ending) = self.ending(client) else { return Err(e) };
        // Nothing more is read from a client that was refused: the task
        // that has the connection drops it (returned, the error would leave
        // the connection ready for queries)
        client.send(PgWireBackendMessage::ErrorResponse(ErrorInfo::from(e).into())).await?;
        client.flush().await?;
        ending.2.store(true, std::sync::atomic::Ordering::Relaxed);
        ending.0.notify_one();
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
fn datum_send(d: &Datum) -> Option<Vec<u8>> {
    Some(match d {
        Datum::Null => return None,
        Datum::Bool(v) => vec![*v as u8],
        Datum::Int2(v) => v.to_be_bytes().to_vec(),
        Datum::Int4(v) => v.to_be_bytes().to_vec(),
        Datum::Int8(v) => v.to_be_bytes().to_vec(),
        Datum::Float4(v) => v.to_be_bytes().to_vec(),
        Datum::Float8(v) => v.to_be_bytes().to_vec(),
        Datum::Text(v) => v.as_bytes().to_vec(),
        // jsonb_send: a version byte, then the text
        Datum::Jsonb(j) => {
            let mut b = vec![1u8];
            b.extend_from_slice(j.to_text().as_bytes());
            b
        }
        // jsonpath_send: likewise
        Datum::JsonPath(p) => [&[1], p.to_string().as_bytes()].concat(),
        // byteasend: the bytes themselves
        Datum::Bytea(v) => v.to_vec(),
        Datum::Geo(g) => rustyelephant_core::adt::geo::send(g),
        Datum::Basic(b) => rustyelephant_core::adt::basic::send(b),
        Datum::TsVector(v) => rustyelephant_core::adt::tsvector::send(v),
        Datum::TsQuery(q) => rustyelephant_core::adt::tsquery::send(q),
        Datum::Numeric(n) => {
            let mut b = BytesMut::new();
            NumericWire(n.clone()).to_sql(&Type::NUMERIC, &mut b).ok()?;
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
                match datum_send(it) {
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
        Datum::Range(r) => span_send(r.span.as_ref()),
        Datum::Multirange(m) => {
            let mut b = (m.ranges.len() as i32).to_be_bytes().to_vec();
            for r in &m.ranges {
                let v = span_send(Some(r));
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
                match datum_send(v) {
                    None => b.extend_from_slice(&(-1i32).to_be_bytes()),
                    Some(v) => {
                        b.extend_from_slice(&(v.len() as i32).to_be_bytes());
                        b.extend_from_slice(&v);
                    }
                }
            }
            b
        }
        other => datetime_send(other)?,
    })
}

/// The flags of a range, and its bounds, each behind its length
fn span_send(s: Option<&(Bound, Bound)>) -> Vec<u8> {
    let mut b = vec![rustyelephant_core::adt::rangetypes::flags(s)];
    for v in s.iter().flat_map(|(l, u)| [&l.val, &u.val]).flatten() {
        let v = datum_send(v).unwrap_or_default();
        b.extend_from_slice(&(v.len() as i32).to_be_bytes());
        b.extend_from_slice(&v);
    }
    b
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
    let s = std::str::from_utf8(b).map_err(|_| PgError::new("22021", "invalid byte sequence for encoding \"UTF8\""))?;
    rustyelephant_core::types::datum_from_text(s, ty)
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
            t if t.is_string() => Datum::Text(String::from_utf8(v.to_vec()).ok()?),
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

fn encode_row(encoder: &mut DataRowEncoder, fields: &[FieldInfo], row: &[Datum]) -> PgWireResult<DataRow> {
    for (i, d) in row.iter().enumerate() {
        let f = &fields[i];
        let ty = f.datatype().clone();
        let opts = f.format_options().clone();
        if f.format() == FieldFormat::Text {
            // use rustyelephant's own output functions for exact PostgreSQL text output
            // (arrays go out as raw bytes: pgwire would quote them again)
            if let Datum::Array(_) = d {
                encoder.encode_field_with_type_and_format(&RawWire(d.to_text().unwrap_or_default().into_bytes()), &ty, FieldFormat::Text, &opts)?;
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
            Datum::Text(v) => encoder.encode_field_with_type_and_format(v, &ty, FieldFormat::Binary, &opts)?,
            other => encoder.encode_field_with_type_and_format(&RawWire(datum_send(other).unwrap_or_default()), &ty, FieldFormat::Binary, &opts)?,
        }
    }
    Ok(encoder.take_row())
}

fn encode_rows(fields: Arc<Vec<FieldInfo>>, rows: Vec<Vec<Datum>>) -> PgWireResult<Vec<PgWireResult<DataRow>>> {
    let mut encoder = DataRowEncoder::new(fields.clone());
    rows.iter().map(|r| encode_row(&mut encoder, &fields, r).map(Ok)).collect()
}

// ----------------------------------------------------------------------
// Results on their way (printtup.c): the thread that runs a statement
// encodes its rows and passes them on in batches to the connection's task
// ----------------------------------------------------------------------

/// What the connection's task is to send
enum Event {
    /// notices, and the columns of a result or the number of those of a COPY
    Begin(Notices, Begin),
    Rows(Vec<DataRow>),
    Lines(Vec<Vec<u8>>),
    Flush,
    /// a statement is over; how many rows or lines there were
    Complete(Box<Result<ExecResult, PgError>>, usize),
}

enum Begin {
    Rows(Arc<Vec<FieldInfo>>),
    Copy(usize),
}

fn lost() -> PgError {
    PgError::new("08006", "connection to client lost")
}

/// The rows wait until there are so many bytes of them (the first ones of a
/// result until there are PQ_SEND_BUFFER_SIZE), or the result ends. Nothing
/// goes out before that: clients may count on hearing nothing from a query
/// string while one of its statements waits
const BATCH: usize = 1 << 15;
const FIRST: usize = 1 << 13;
/// and so many batches until the client has taken some
const BATCHES: usize = 4;

struct ToClient {
    tx: tokio::sync::mpsc::Sender<Event>,
    interrupt: Interrupt,
    format: Format,
    /// the simple protocol: a statement can have several results
    several: bool,
    encoder: Option<(Arc<Vec<FieldInfo>>, DataRowEncoder)>,
    begin: Option<(Notices, Begin)>,
    rows: Vec<DataRow>,
    lines: Vec<Vec<u8>>,
    bytes: usize,
    count: usize,
    sent: bool,
    /// the statement is done: see DestReceiver::over()
    over: bool,
    /// what the statement had allocated before the first of these rows
    before: isize,
}

impl ToClient {
    fn new(tx: tokio::sync::mpsc::Sender<Event>, interrupt: Interrupt, format: Format, several: bool) -> ToClient {
        ToClient { tx, interrupt, format, several, encoder: None, begin: None, rows: vec![], lines: vec![], bytes: 0, count: 0, sent: false, over: false, before: 0 }
    }

    fn reset(&mut self) {
        (self.encoder, self.begin, self.bytes, self.count, self.sent) = (None, None, 0, 0, false);
        (self.rows, self.lines) = (vec![], vec![]);
    }

    /// This waits if the client is slow, and maybe for ever if it does not
    /// read: until the statement is cancelled or, if it is over anyway, the
    /// session is terminated
    fn send(&mut self, e: Event) -> Result<(), PgError> {
        use tokio::sync::mpsc::error::TrySendError;
        let mut e = match self.tx.try_send(e) {
            Ok(()) => return Ok(()),
            Err(TrySendError::Full(e)) => Some(e),
            Err(TrySendError::Closed(_)) => return Err(lost()),
        };
        let runtime = tokio::runtime::Handle::current();
        loop {
            let place = runtime.block_on(async { tokio::time::timeout(std::time::Duration::from_millis(100), self.tx.reserve()).await });
            match place {
                Ok(Ok(place)) => {
                    place.send(e.take().expect("it is sent once"));
                    return Ok(());
                }
                Ok(Err(_)) => return Err(lost()),
                Err(_) if self.over && self.interrupt.is_terminated() => return Err(lost()),
                Err(_) if self.over => {}
                Err(_) => rustyelephant_core::interrupt::check_for_interrupts()?,
            }
        }
    }

    fn flush(&mut self) -> Result<(), PgError> {
        let (rows, lines) = (std::mem::take(&mut self.rows), std::mem::take(&mut self.lines));
        if self.bytes > 0 {
            // another thread frees them
            rustyelephant_core::memory::give_away(rustyelephant_core::memory::used() - self.before);
        }
        self.bytes = 0;
        if let Some((n, b)) = self.begin.take() {
            self.send(Event::Begin(n, b))?;
        }
        self.sent = true;
        if !rows.is_empty() {
            self.send(Event::Rows(rows))?;
        }
        if !lines.is_empty() {
            self.send(Event::Lines(lines))?;
        }
        Ok(())
    }

    fn grown(&mut self, bytes: usize) -> Result<(), PgError> {
        self.count += 1;
        self.bytes += bytes + 1;
        if self.bytes >= if self.sent { BATCH } else { FIRST } { self.flush().and_then(|()| self.send(Event::Flush)) } else { Ok(()) }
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
        if !self.several {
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
        if self.bytes == 0 {
            self.before = rustyelephant_core::memory::used();
        }
        let row = encode_row(encoder, fields, &row).map_err(|e| PgError::new("XX000", e.to_string()))?;
        let n = row.data.len();
        self.rows.push(row);
        self.grown(n)
    }

    fn copy_startup(&mut self, columns: usize, notices: Notices) {
        self.reset();
        self.begin = Some((notices, Begin::Copy(columns)));
    }

    fn copy_line(&mut self, line: Vec<u8>) -> Result<(), PgError> {
        if self.bytes == 0 {
            self.before = rustyelephant_core::memory::used() - line.capacity() as isize;
        }
        let n = line.len();
        self.lines.push(line);
        self.grown(n)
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
        let left = self.begin.is_some() || !self.rows.is_empty() || !self.lines.is_empty();
        let r = if left { self.flush().and(r) } else { r };
        let n = self.count;
        self.reset();
        let _ = self.send(Event::Complete(Box::new(r), n));
        self.over = false;
    }
}

impl Backend {
    /// Send what a running statement gives, until the thread that runs it
    /// has let go of its end. `describe`: with RowDescription. The error, if
    /// one ended it, is for the caller to send
    async fn forward<C>(&self, client: &mut C, sess: &ConnSession, mut rx: tokio::sync::mpsc::Receiver<Event>, describe: bool) -> PgWireResult<Forwarded>
    where
        C: ClientInfo + Sink<PgWireBackendMessage> + Unpin + Send,
        PgWireError: From<<C as Sink<PgWireBackendMessage>>::Error>,
    {
        let mut done = Forwarded::default();
        while let Some(e) = rx.recv().await {
            sess.alive().await;
            match e {
                Event::Begin(notices, b) => {
                    send_notices(client, &notices).await?;
                    match b {
                        Begin::Rows(fields) if describe => client.feed(PgWireBackendMessage::RowDescription(RowDescription::new(fields.iter().map(FieldDescription::from).collect()))).await?,
                        Begin::Rows(_) => {}
                        Begin::Copy(n) => client.feed(PgWireBackendMessage::CopyOutResponse(CopyOutResponse::new(0, n as i16, vec![0; n]))).await?,
                    }
                }
                Event::Rows(rows) => {
                    for r in rows {
                        client.feed(PgWireBackendMessage::DataRow(r)).await?;
                    }
                }
                Event::Lines(lines) => {
                    for l in lines {
                        client.feed(PgWireBackendMessage::CopyData(CopyData::new(l.into()))).await?;
                    }
                }
                Event::Flush => client.flush().await?,
                Event::Complete(r, n) => {
                    done.statements += 1;
                    match *r {
                        Ok(mut r) => {
                            send_notices(client, &std::mem::take(&mut r.notices)).await?;
                            match &r.copy {
                                Some(CopyIo::In { columns }) => {
                                    client.send(PgWireBackendMessage::CopyInResponse(CopyInResponse::new(0, *columns as i16, vec![0; *columns]))).await?;
                                    done.copy_in = true;
                                    continue;
                                }
                                Some(CopyIo::Out { .. }) => client.feed(PgWireBackendMessage::CopyDone(CopyDone::new())).await?,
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
                            client.feed(PgWireBackendMessage::CommandComplete(CommandComplete::new(tag))).await?;
                        }
                        Err(mut e) => {
                            if let Some(x) = &mut e.extra {
                                send_notices(client, &std::mem::take(&mut x.notices)).await?;
                            }
                            done.error = Some(e);
                        }
                    }
                }
            }
        }
        sess.alive().await;
        Ok(done)
    }
}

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
                let n = rows.0.lock().unwrap_or_else(|e| e.into_inner()).len();
                QueryResponse::new(fields, stream::iter((0..n).map(move |i| {
                    sess.set_output_ctx();
                    let mut rows = rows.0.lock().unwrap_or_else(|e| e.into_inner());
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
    for (severity, n) in notices {
        let code = match (*severity, n.contains("no transaction") || n.contains("transaction blocks")) {
            ("WARNING", true) => "25P01",
            ("WARNING", false) => "25001",
            _ => "00000",
        };
        // message, and maybe its detail, hint, SQLSTATE and context
        let mut parts = n.split('\u{1}').map(str::to_string);
        let mut part = || parts.next().filter(|p| !p.is_empty());
        let mut info = ErrorInfo::new(severity.to_string(), code.to_string(), part().unwrap_or_default());
        info.detail = part();
        info.hint = part();
        if let Some(c) = part() {
            info.code = c;
        }
        info.where_context = part();
        client.feed(PgWireBackendMessage::NoticeResponse(NoticeResponse::from(info))).await?;
    }
    Ok(())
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
        let (tx, rx) = tokio::sync::mpsc::channel(BATCHES);
        // statements may block on row locks: run them off the async workers
        let s2 = sess.clone();
        let running = tokio::task::spawn_blocking(move || {
            let mut s = s2.session.lock().unwrap_or_else(|e| e.into_inner());
            s.dest = Some(std::cell::RefCell::new(Box::new(ToClient::new(tx, s2.interrupt.clone(), Format::UnifiedText, true))));
            // (the sender goes too if this panics)
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| s.execute_sql(&query.query))).map_err(|e| {
                s.dest = None;
                std::panic::resume_unwind(e)
            });
            s.dest = None;
            s.transaction_status()
        });
        let done = self.forward(client, &sess, rx, true).await?;
        let status = running.await.map_err(|e| PgWireError::ApiError(Box::new(e)))?;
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
            self.send_notifications(client, &sess).await?;
        }
        send_ready_for_query(client, wire_status(status)).await?;
        if idle {
            sess.idle();
        }
        Ok(())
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
    stmt: Statement,
    text: Arc<str>,
}

#[async_trait]
impl QueryParser for OxideQueryParser {
    type Statement = Parsed;

    async fn parse_sql<C>(&self, _client: &C, sql: &str, _types: &[Option<Type>]) -> PgWireResult<Option<Parsed>>
    where
        C: ClientInfo + Unpin + Send + Sync,
    {
        Ok(Session::parse_one(sql).map_err(user_error)?.map(|stmt| Parsed { stmt, text: sql.into() }))
    }

    fn get_parameter_types(&self, _stmt: &Parsed) -> PgWireResult<Vec<Type>> {
        Ok(vec![])
    }

    fn get_result_schema(&self, _stmt: &Parsed, _format: Option<&Format>) -> PgWireResult<Vec<FieldInfo>> {
        Ok(vec![])
    }
}

type Ready = (Arc<ConnSession>, Statement, Vec<Datum>, Vec<Option<DataType>>);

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
        let (s2, st) = (sess.clone(), stmt.clone());
        let described = tokio::task::spawn_blocking(move || {
            let mut s = s2.session.lock().unwrap_or_else(|e| e.into_inner());
            s.begin_query(&text, Some(&name));
            s.client_runs(&id);
            s.describe(&st, &hints)
        });
        let types = match described.await.map_err(|e| PgWireError::ApiError(Box::new(e)))? {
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
                match portal.parameters.get(i).cloned().flatten() {
                    None => None,
                    Some(b) => Some(datetime_recv(&dt, &b).ok_or_else(|| user_error(PgError::new("22P03", "invalid binary date/time parameter")))?),
                }
            }
            DataType::Oid if portal.parameter_format.format_for(i) == FieldFormat::Binary => portal.parameter::<u32>(i, &ty)?.map(Datum::Oid),
            DataType::Json | DataType::Jsonb | DataType::JsonPath => {
                let binary = portal.parameter_format.format_for(i) == FieldFormat::Binary;
                match portal.parameters.get(i).cloned().flatten() {
                    None => None,
                    Some(b) => Some(json_recv(&b, &dt, binary).map_err(user_error)?),
                }
            }
            DataType::Geo(g) => {
                let binary = portal.parameter_format.format_for(i) == FieldFormat::Binary;
                match portal.parameters.get(i).cloned().flatten() {
                    None => None,
                    Some(b) if binary => Some(rustyelephant_core::adt::geo::datum(rustyelephant_core::adt::geo::recv(g, &b).map_err(user_error)?)),
                    Some(b) => {
                        let s = std::str::from_utf8(&b).map_err(|_| user_error(PgError::new("22021", "invalid byte sequence for encoding \"UTF8\"")))?;
                        Some(rustyelephant_core::types::datum_from_text(s, &dt).map_err(user_error)?)
                    }
                }
            }
            DataType::TsVector | DataType::TsQuery if portal.parameter_format.format_for(i) == FieldFormat::Binary => match portal.parameters.get(i).cloned().flatten() {
                None => None,
                Some(b) => Some(text_search_recv(&dt, &b).map_err(user_error)?),
            },
            DataType::Basic(t) if portal.parameter_format.format_for(i) == FieldFormat::Binary => match portal.parameters.get(i).cloned().flatten() {
                None => None,
                Some(b) => Some(rustyelephant_core::adt::basic::recv(t, &b).map_err(user_error)?),
            },
            // bytearecv: the bytes themselves
            DataType::Bytea if portal.parameter_format.format_for(i) == FieldFormat::Binary => {
                portal.parameters.get(i).cloned().flatten().map(|b| rustyelephant_core::adt::bytea::datum(b.to_vec()))
            }
            DataType::Bytea => match portal.parameters.get(i).cloned().flatten() {
                None => None,
                Some(b) => {
                    let s = String::from_utf8(b.to_vec()).map_err(|_| user_error(PgError::new("22021", "invalid byte sequence for encoding \"UTF8\"")))?;
                    Some(rustyelephant_core::adt::bytea::datum(rustyelephant_core::adt::bytea::byteain(&s).map_err(user_error)?))
                }
            },
            DataType::Array(ref e) if portal.parameter_format.format_for(i) == FieldFormat::Binary => {
                match portal.parameters.get(i).cloned().flatten() {
                    None => None,
                    Some(b) => Some(array_recv(e, &b).ok_or_else(|| user_error(PgError::new("22P03", "invalid binary array parameter")))?),
                }
            }
            DataType::Numeric(_) if portal.parameter_format.format_for(i) == FieldFormat::Binary => {
                match portal.parameters.get(i).cloned().flatten() {
                    None => None,
                    Some(b) => Some(Datum::Numeric(numeric_recv(&b).ok_or_else(|| {
                        user_error(PgError::new("22P03", "invalid binary numeric parameter"))
                    })?)),
                }
            }
            DataType::Range(o) | DataType::Multirange(o) if o < rustyelephant_core::pgcat::FIRST_NORMAL_OID => {
                let binary = portal.parameter_format.format_for(i) == FieldFormat::Binary;
                match portal.parameters.get(i).cloned().flatten() {
                    None => None,
                    Some(b) if binary => Some(range_recv(&dt, &b).map_err(user_error)?),
                    Some(b) => {
                        let s = std::str::from_utf8(&b).map_err(|_| user_error(PgError::new("22021", "invalid byte sequence for encoding \"UTF8\"")))?;
                        Some(rustyelephant_core::types::datum_from_text(s, &dt).map_err(user_error)?)
                    }
                }
            }
            // the session knows them
            ref t if rustyelephant_core::pgtype::is_users(t) => portal.parameter::<String>(i, &Type::TEXT)?.map(Datum::Text),
            _ => portal.parameter::<String>(i, &Type::TEXT)?.map(|s| {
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
        match StoredStatement::parse(client, &message, self.parser.clone()).await? {
            Some(stmt) => {
                if !own_name(&name).is_empty() {
                    let hints: Vec<Option<DataType>> = stmt.parameter_types.iter().map(hint_from_type).collect();
                    let (sess, name, p) = (self.session(client), name.clone(), stmt.statement.clone());
                    // (what is wrong with it is said when it is described or
                    // bound)
                    let _ = tokio::task::spawn_blocking(move || sess.session.lock().unwrap_or_else(|e| e.into_inner()).client_prepared(&name, &p.stmt, &hints, &p.text)).await;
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
            let columns = self.session(client).session.lock().unwrap_or_else(|e| e.into_inner()).cursor_columns(name);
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
            self.session(client).session.lock().unwrap_or_else(|e| e.into_inner()).client_closed(name);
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
        let (tx, rx) = tokio::sync::mpsc::channel(BATCHES);
        let (s2, format) = (sess.clone(), portal.result_column_format.clone());
        let running = tokio::task::spawn_blocking(move || {
            let mut s = s2.session.lock().unwrap_or_else(|e| e.into_inner());
            // the statements up to the next Sync share an implicit block
            s.begin_pipeline();
            s.dest = Some(std::cell::RefCell::new(Box::new(ToClient::new(tx, s2.interrupt.clone(), format, false))));
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| s.execute_stmt(&stmt, &params, &hints)));
            let dest = s.dest.take().expect("it was put there");
            match r {
                Ok(r) => dest.into_inner().complete(r),
                Err(e) => {
                    drop(dest);
                    std::panic::resume_unwind(e)
                }
            }
        });
        let done = self.forward(client, &sess, rx, false).await?;
        running.await.map_err(|e| PgWireError::ApiError(Box::new(e)))?;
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
        let s2 = sess.clone();
        let result = tokio::task::spawn_blocking(move || {
            let mut s = s2.session.lock().unwrap_or_else(|e| e.into_inner());
            s.begin_pipeline();
            s.execute_stmt(&stmt, &params, &hints)
        })
        .await
        .map_err(|e| PgWireError::ApiError(Box::new(e)))?;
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
        let s2 = sess.clone();
        let (r, notices, status) = tokio::task::spawn_blocking(move || {
            let mut s = s2.session.lock().unwrap_or_else(|e| e.into_inner());
            let r = s.sync();
            s.end_query();
            (r, s.take_notices(), s.transaction_status())
        })
        .await
        .map_err(|e| PgWireError::ApiError(Box::new(e)))?;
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
        let (params, cols) = sess.session.lock().unwrap_or_else(|e| e.into_inner()).describe(&stmt.statement.stmt, &hints).map_err(user_error)?;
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
        let (_, cols) = sess.session.lock().unwrap_or_else(|e| e.into_inner()).describe(&portal.statement.statement.stmt, &hints).map_err(user_error)?;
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
        sess.session.lock().unwrap_or_else(|e| e.into_inner()).copy_in_data(&copy_data.data);
        Ok(())
    }

    async fn on_copy_done<C>(&self, client: &mut C, _done: CopyDone) -> PgWireResult<()>
    where
        C: ClientInfo + Sink<PgWireBackendMessage> + Unpin + Send + Sync,
        C::Error: Debug,
        PgWireError: From<<C as Sink<PgWireBackendMessage>>::Error>,
    {
        let sess = self.session_for_statement(client);
        let s2 = sess.clone();
        let (result, status) = tokio::task::spawn_blocking(move || {
            let mut s = s2.session.lock().unwrap_or_else(|e| e.into_inner());
            (s.copy_in_done(), s.transaction_status())
        })
        .await
        .map_err(|e| PgWireError::ApiError(Box::new(e)))?;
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
            let mut s = sess.session.lock().unwrap_or_else(|e| e.into_inner());
            (s.copy_in_fail(&fail.message), s.transaction_status())
        };
        if matches!(status, TxnStatus::Idle) && matches!(client.state(), PgWireConnectionState::CopyInProgress(false)) {
            sess.nearly_idle();
        }
        PgWireError::UserError(Box::new(to_wire_error(e)))
    }
}

struct Factory {
    backend: Arc<Backend>,
}

/// Every error that a client gets comes by here. One before a statement
/// runs (Parse, Bind, Describe) ends the transaction as any other does
struct Failing;

impl pgwire::api::ErrorHandler for Failing {
    fn on_error<C>(&self, client: &C, _error: &mut PgWireError)
    where
        C: ClientInfo,
    {
        if let Some(s) = client.session_extensions().get::<ConnSession>() {
            s.session.lock().unwrap_or_else(|e| e.into_inner()).fail();
        }
    }
}

impl PgWireServerHandlers for Factory {
    fn simple_query_handler(&self) -> Arc<impl SimpleQueryHandler> {
        self.backend.clone()
    }
    fn extended_query_handler(&self) -> Arc<impl ExtendedQueryHandler> {
        self.backend.clone()
    }
    fn startup_handler(&self) -> Arc<impl StartupHandler> {
        self.backend.clone()
    }
    fn copy_handler(&self) -> Arc<impl CopyHandler> {
        self.backend.clone()
    }
    fn error_handler(&self) -> Arc<impl pgwire::api::ErrorHandler> {
        Arc::new(Failing)
    }
    fn cancel_handler(&self) -> Arc<impl CancelHandler> {
        self.backend.clone()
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
    // sessions run on tokio's threads: give them room for nested statements
    rustyelephant_core::stack::set_stack_size(rustyelephant_core::stack::SESSION_STACK);
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(rustyelephant_core::stack::SESSION_STACK)
        .build()
        .expect("tokio runtime")
        // the listener too: a task on the main thread has its small stack
        .block_on(async { tokio::spawn(serve()).await.expect("server task") })
}

/// Until the session was terminated and no statement runs that would tell
/// the client itself
async fn terminated(e: &Ending) {
    e.0.notified().await;
    loop {
        // (a statement that is about to start gets the lock first)
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        let sess = e.1.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(std::sync::Weak::upgrade);
        let idle = sess.is_none_or(|s| s.session.try_lock().is_ok());
        if idle {
            return;
        }
    }
}

/// The messages of NOTIFY for a client that waits (HandleNotifyInterrupt()
/// while idle). They go past pgwire, which waits for the client: nothing of
/// its own is on the way after a ReadyForQuery, and it does not go on before
/// this is done, as both are in one task
async fn deliver(e: &Ending, db: &Database, socket: &std::net::TcpStream, writer: &mut Option<TcpStream>) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt;
    let Some(sess) = e.1.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(std::sync::Weak::upgrade) else { return Ok(()) };
    // (when it is idle, this is called again)
    if sess.state.load(std::sync::atomic::Ordering::SeqCst) != IDLE {
        return Ok(());
    }
    loop {
        let more = db.storage.notifications.read(sess.key.0);
        if more.is_empty() {
            return Ok(());
        }
        let mut buf = bytes::BytesMut::new();
        for n in more {
            NotificationResponse::new(n.pid, n.channel, n.payload).encode(&mut buf).map_err(std::io::Error::other)?;
        }
        if writer.is_none() {
            *writer = Some(TcpStream::from_std(socket.try_clone()?)?);
        }
        writer.as_mut().expect("just made").write_all(&buf).await?;
    }
}

/// The FATAL error for a client that did not ask anything
fn farewell(s: &std::net::TcpStream) {
    fatal(s, "57P01", rustyelephant_core::interrupt::TERMINATED);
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
        Ok(tz) => *db.default_timezone.lock().unwrap_or_else(|e| e.into_inner()) = tz.name().to_string(),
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
    let connections = backend.connections.clone();
    let factory = Arc::new(Factory { backend });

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
        let f = factory.clone();
        let connections = connections.clone();
        let db = db.clone();
        tokio::spawn(async move {
            let ending = Ending::default();
            connections.lock().unwrap_or_else(|e| e.into_inner()).insert(addr, ending.clone());
            // pg_terminate_backend() has to reach a client that is silent
            let both = socket.into_std().and_then(|s| Ok((s.try_clone()?, TcpStream::from_std(s)?)));
            let Ok((spare, socket)) = both else { return };
            {
                let mut serving = std::pin::pin!(process_socket(socket, None, f));
                let mut over = std::pin::pin!(terminated(&ending));
                let mut writer = None;
                loop {
                    tokio::select! {
                        r = &mut serving => {
                            if let Err(e) = r {
                                eprintln!("connection error: {e}");
                            }
                            break;
                        }
                        _ = &mut over => {
                            if !ending.2.load(std::sync::atomic::Ordering::Relaxed) {
                                farewell(&spare);
                            }
                            break;
                        }
                        _ = ending.3.notified() => {
                            tokio::select! {
                                // (a client that is gone: pgwire finds out, too)
                                _ = deliver(&ending, &db, &spare, &mut writer) => {}
                                // (it may have a part of a message)
                                _ = &mut over => break,
                            }
                        }
                    }
                }
            }
            connections.lock().unwrap_or_else(|e| e.into_inner()).remove(&addr);
        });
    }
}
