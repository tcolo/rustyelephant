//! A client's connection (tcop/postgres.c PostgresMain(), libpq/pqcomm.c).
//!
//! As a backend of PostgreSQL is one process, a session here is one thread:
//! it reads the client's messages, runs its statements and sends the
//! answers, and no other thread has to wake up for that. What there is to
//! send is collected (PqSendBuffer) and goes out after a ReadyForQuery, for
//! a Flush, when there is much of it, and at the latest before the thread
//! waits for the client.
//!
//! The messages themselves, and what each of them does to the state of the
//! protocol, are pgwire's.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use std::io::{self, ErrorKind, Write};
use std::net::{SocketAddr, TcpStream};
use std::pin::{Pin, pin};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::{Buf, BytesMut};
use pgwire::api::{ClientInfo, PgWireConnectionState};
use pgwire::messages::response::NotificationResponse;
use pgwire::messages::startup::ParameterStatus;
use pgwire::messages::{PgWireBackendMessage, PgWireFrontendMessage};
use pgwire::tokio::server::{MaybeTls, negotiate_tls, process_error, process_message};
use rustyelephant_core::{PgError, encoding};
use rustyelephant_core::interrupt::{Interrupt, Reason, check_for_interrupts, terminating};
use tokio::io::{AsyncReadExt, AsyncWrite};
use tokio::sync::Notify;
use tokio_util::codec::{Decoder, Framed, FramedParts};

use crate::{Backend, ConnSession, Connections, NEARLY, Parsed, farewell, lock, terminated};

/// authentication_timeout
const STARTUP_TIMEOUT: Duration = Duration::from_secs(60);
/// pgwire's own messages go out when there are so many bytes of them
const MUCH: usize = 1 << 16;
const READ: usize = 1 << 13;

/// What others know of a connection
pub struct Connection {
    /// notified when the session is terminated or the client was refused
    pub over: Notify,
    pub session: Mutex<Option<Weak<ConnSession>>>,
    /// the client was refused, and knows it
    pub refused: AtomicBool,
    /// there are messages of NOTIFY for the session
    pub messages: Notify,
    pub out: Out,
    /// a message is worked on, and nothing came after it so far
    busy: AtomicBool,
}

/// The way to the client
pub struct Out {
    socket: TcpStream,
    buf: Mutex<BytesMut>,
    pub interrupt: OnceLock<Interrupt>,
}

pub fn lost() -> PgError {
    PgError::new("08006", "connection to client lost")
}

impl Out {
    pub fn socket(&self) -> &TcpStream {
        &self.socket
    }

    /// The messages that wait
    pub fn buffer(&self) -> MutexGuard<'_, BytesMut> {
        lock(&self.buf)
    }

    pub fn put(&self, m: PgWireBackendMessage) -> Result<(), PgError> {
        let wrong = |e: pgwire::error::PgWireError| PgError::new("XX000", e.to_string());
        if !encoding::client_differs() {
            return m.encode(&mut self.buffer()).map_err(wrong);
        }
        let mut b = BytesMut::new();
        m.encode(&mut b).map_err(wrong)?;
        for_client(&b, &mut self.buffer());
        Ok(())
    }

    /// internal_flush(): send everything. This waits if the client is slow,
    /// and maybe for ever if it does not read: until the statement is
    /// cancelled or, if it is over anyway, the session is terminated
    pub fn send(&self, running: bool) -> Result<(), PgError> {
        let mut buf = self.buffer();
        while !buf.is_empty() {
            match (&self.socket).write(&buf) {
                Ok(0) => return Err(lost()),
                Ok(n) => buf.advance(n),
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    if running {
                        check_for_interrupts()?;
                    } else if self.interrupt.get().map_or_else(terminating, Interrupt::is_terminated) {
                        return Err(lost());
                    }
                    wait_writable(&self.socket, Duration::from_millis(100));
                }
                Err(_) => return Err(lost()),
            }
        }
        if buf.capacity() > 4 * MUCH {
            *buf = BytesMut::new();
        }
        Ok(())
    }

    /// Is the client gone? (Not if it has sent something else before)
    fn is_closed(&self) -> bool {
        match self.socket.peek(&mut [0]) {
            Ok(n) => n == 0,
            Err(e) => !matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted),
        }
    }
}

/// pg_server_to_client() for the texts of messages. The rows and the data of
/// a COPY have been converted before
fn for_client(mut messages: &[u8], out: &mut BytesMut) {
    while let Some((kind, len)) = messages.first().zip(messages.get(1..5)) {
        let len = u32::from_be_bytes(len.try_into().expect("four bytes")) as usize + 1;
        let Some(m) = messages.get(..len) else { break };
        messages = &messages[len..];
        // before a text, in a field of RowDescription or of an error, or behind
        // one there are bytes that are none
        let (start, before, behind) = match kind {
            b'T' => (7, 0, 18),
            b'E' | b'N' => (5, 1, 0),
            b'A' => (9, 0, 0),
            b'S' | b'C' => (5, 0, 0),
            _ => {
                out.extend_from_slice(m);
                continue;
            }
        };
        if m.is_ascii() {
            out.extend_from_slice(m);
            continue;
        }
        let at = out.len();
        // an error that cannot be sent is another one
        if *kind == b'E'
            && let Some(e) = m[start..].split(|c| *c == 0).find_map(|t| encoding::to_client(&String::from_utf8_lossy(t)).err())
        {
            let mut b = BytesMut::new();
            let _ = PgWireBackendMessage::ErrorResponse(crate::to_wire_error(e).into()).encode(&mut b);
            out.extend_from_slice(&b);
            continue;
        }
        out.extend_from_slice(&m[..start]);
        let mut rest = &m[start..];
        while rest.len() > before {
            let end = rest[before..].iter().position(|c| *c == 0).map_or(rest.len(), |i| i + before);
            out.extend_from_slice(&rest[..before]);
            // (of a notice, the statement is over)
            let text = String::from_utf8_lossy(&rest[before..end]);
            match encoding::to_client(&text) {
                Ok(t) => out.extend_from_slice(&t),
                Err(_) => {
                    for c in text.chars() {
                        let mut b = [0; 4];
                        out.extend_from_slice(&encoding::to_client(c.encode_utf8(&mut b)).unwrap_or((b"?" as &[u8]).into()));
                    }
                }
            }
            let next = (end + 1 + behind).min(rest.len());
            out.extend_from_slice(&rest[end..next]);
            rest = &rest[next..];
        }
        out.extend_from_slice(rest);
        let len = (out.len() - at - 1) as u32;
        out[at + 1..at + 5].copy_from_slice(&len.to_be_bytes());
    }
}

/// pq_getmsgstring(): the texts of the message that comes next, if all of it
/// is there, as the server wants them. The message is gone if they are wrong
fn for_server(input: &mut BytesMut) -> Result<(), PgError> {
    let Some((kind, len)) = input.first().copied().zip(input.get(1..5)) else { return Ok(()) };
    let len = u32::from_be_bytes(len.try_into().expect("four bytes")) as usize + 1;
    // (before the texts, and how many there are)
    let (start, count) = match kind {
        b'Q' | b'E' | b'f' => (5, 1),
        b'P' | b'B' => (5, 2),
        b'D' | b'C' => (6, 1),
        _ => return Ok(()),
    };
    let Some(m) = input.get(..len).filter(|m| m.len() > start) else { return Ok(()) };
    let mut at = start;
    for _ in 0..count {
        at += m[at..].iter().position(|c| *c == 0).map_or(m.len() - at, |i| i + 1);
    }
    if kind == b'B'
        && let Err(e) = check_parameters(&m[at..])
    {
        input.advance(len);
        return Err(e);
    }
    let texts = &m[start..at];
    if texts.is_ascii() {
        return Ok(());
    }
    let mut converted = Vec::with_capacity(texts.len());
    for t in texts.split_inclusive(|c| *c == 0) {
        match encoding::from_client(t.strip_suffix(b"\0").unwrap_or(t)) {
            Ok(s) => converted.extend_from_slice(s.as_bytes()),
            Err(e) => {
                input.advance(len);
                return Err(e);
            }
        }
        converted.push(0);
    }
    if converted == texts {
        return Ok(());
    }
    let mut whole = BytesMut::with_capacity(input.len() + converted.len() - texts.len());
    whole.extend_from_slice(&m[..start]);
    whole.extend_from_slice(&converted);
    whole.extend_from_slice(&m[at..]);
    let now = (whole.len() - 1) as u32;
    whole[1..5].copy_from_slice(&now.to_be_bytes());
    whole.extend_from_slice(&input[len..]);
    *input = whole;
    Ok(())
}

/// exec_bind_message(): are the parameters of text in the client's encoding?
/// (Of those in binary the types are not known yet)
fn check_parameters(b: &[u8]) -> Result<(), PgError> {
    let two = |at: usize| b.get(at..at + 2).map(|x| u16::from_be_bytes([x[0], x[1]]));
    let n = two(0).unwrap_or(0) as usize;
    let mut at = 2 * n + 4;
    for i in 0..two(2 * n + 2).unwrap_or(0) as usize {
        let Some(len) = b.get(at..at + 4).map(|l| i32::from_be_bytes(l.try_into().expect("four bytes"))) else { break };
        at += 4;
        let Some(v) = b.get(at..at + len.max(0) as usize) else { break };
        at += v.len();
        if !v.is_ascii() && two(2 + 2 * if n == 1 { 0 } else { i }).is_none_or(|f| n == 0 || f == 0) {
            encoding::from_client(v)?;
        }
    }
    Ok(())
}

/// ReportChangedGUCOptions(): right before the ReadyForQuery that waits
fn report_settings(c: &Connection, changed: Vec<(&'static str, String)>) {
    let mut b = c.out.buffer();
    let n = b.len();
    let ready = if n >= 6 && b[n - 6..n - 1] == [b'Z', 0, 0, 0, 5] { b.split_off(n - 6) } else { BytesMut::new() };
    drop(b);
    for (k, v) in changed {
        let _ = c.out.put(PgWireBackendMessage::ParameterStatus(ParameterStatus::new(k.into(), v)));
    }
    c.out.buffer().extend_from_slice(&ready);
}

/// Until the socket takes more, but not longer than `limit`
fn wait_writable(s: &TcpStream, limit: Duration) {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        let mut p = libc::pollfd { fd: s.as_raw_fd(), events: libc::POLLOUT, revents: 0 };
        // SAFETY: one valid pollfd, whose descriptor is open as long as `s`
        unsafe { libc::poll(&mut p, 1, limit.as_millis() as libc::c_int) };
    }
    #[cfg(not(unix))]
    {
        let _ = (s, limit);
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Where pgwire writes to: nothing waits here
struct Wire(Arc<Connection>);

impl AsyncWrite for Wire {
    fn poll_write(self: Pin<&mut Self>, _: &mut Context<'_>, data: &[u8]) -> Poll<io::Result<usize>> {
        let mut b = self.0.out.buffer();
        // (whole messages: pgwire's buffer is always taken as a whole)
        if encoding::client_differs() {
            for_client(data, &mut b);
        } else {
            b.extend_from_slice(data);
        }
        let much = b.len() > MUCH;
        drop(b);
        if much {
            self.0.out.send(false).map_err(|e| io::Error::other(e.message))?;
        }
        Poll::Ready(Ok(data.len()))
    }

    /// (see the top: the connection's loop sends)
    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.0.out.send(false).map_err(|e| io::Error::other(e.message))?;
        Poll::Ready(self.0.out.socket.shutdown(std::net::Shutdown::Write))
    }
}

/// BackendStartup(): a thread for a new client
pub fn start(socket: TcpStream, addr: SocketAddr, backend: Arc<Backend>) {
    let run = move || {
        // (this thread has its own; a wait for the client is one in epoll)
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build();
        match runtime {
            Ok(r) => r.block_on(converse(socket, addr, &backend)),
            Err(e) => eprintln!("could not serve a connection: {e}"),
        }
    };
    let thread = std::thread::Builder::new().name("session".into()).stack_size(rustyelephant_core::stack::SESSION_STACK);
    if let Err(e) = thread.spawn(run) {
        eprintln!("could not start a thread for a connection: {e}");
    }
}

struct Registered<'a>(&'a Connections, SocketAddr);

impl Drop for Registered<'_> {
    fn drop(&mut self) {
        lock(self.0).remove(&self.1);
    }
}

async fn converse(socket: TcpStream, addr: SocketAddr, backend: &Arc<Backend>) {
    let Ok(copy) = socket.try_clone() else { return };
    let out = Out { socket: copy, buf: Default::default(), interrupt: OnceLock::new() };
    let c = Arc::new(Connection { over: Notify::new(), session: Mutex::default(), refused: AtomicBool::new(false), messages: Notify::new(), out, busy: AtomicBool::new(false) });
    lock(&backend.connections).insert(addr, c.clone());
    let _registered = Registered(&backend.connections, addr);
    let Ok(socket) = tokio::net::TcpStream::from_std(socket) else { return };
    let deadline = tokio::time::Instant::now() + STARTUP_TIMEOUT;
    let mut over = pin!(terminated(&c));

    // SSLRequest and GSSENCRequest
    let negotiated = tokio::select! {
        r = negotiate_tls::<Parsed>(socket, None) => r,
        _ = tokio::time::sleep_until(deadline) => return,
        _ = &mut over => return farewell(&c),
    };
    let Ok(Some(framed)) = negotiated else { return };
    let parts = framed.into_parts();
    let MaybeTls::Plain(mut reader) = parts.io else { return };
    let mut input = parts.read_buf;
    let mut client = Framed::from_parts({
        let mut p = FramedParts::new::<PgWireBackendMessage>(Wire(c.clone()), parts.codec);
        p.write_buf = parts.write_buf;
        p
    });

    // how long the client may be silent, and what it is told then
    let mut patience = None;
    loop {
        // ReadCommand()
        let msg = loop {
            // (pgwire does not know this message)
            if input.first() == Some(&b'F') && matches!(client.state(), PgWireConnectionState::ReadyForQuery) {
                match function_call(&mut input) {
                    Ok(Some(call)) => {
                        c.busy.store(input.is_empty(), SeqCst);
                        let done = tokio::select! {
                            biased;
                            r = crate::fastpath::handle(&mut client, backend, &c, call) => r,
                            _ = &mut over => return farewell(&c),
                        };
                        c.busy.store(false, SeqCst);
                        if done.is_err() || c.out.send(false).is_err() {
                            return;
                        }
                        continue;
                    }
                    Ok(None) => {}
                    Err(()) => return,
                }
            } else {
                let busy = matches!(client.state(), PgWireConnectionState::ReadyForQuery | PgWireConnectionState::CopyInProgress(_));
                let extended = !matches!(input.first(), Some(b'Q'));
                if busy && let Err(e) = for_server(&mut input) {
                    if let Some(s) = client.session_extensions().get::<ConnSession>() {
                        lock(&s.session).fail();
                    }
                    if process_error(&mut client, crate::user_error(e), extended).await.is_err() || (!extended && c.out.send(false).is_err()) {
                        return;
                    }
                    continue;
                }
                match client.codec_mut().decode(&mut input) {
                    Ok(Some(m)) => break m,
                    Ok(None) => {}
                    Err(_) => return,
                }
            }
            if c.out.send(false).is_err() {
                return;
            }
            if input.capacity() - input.len() < READ / 2 {
                input.reserve(READ);
            }
            let starting = matches!(client.state(), PgWireConnectionState::AwaitingStartup | PgWireConnectionState::AuthenticationInProgress);
            let too_late = async {
                if starting { tokio::time::sleep_until(deadline).await } else { std::future::pending().await }
            };
            tokio::select! {
                biased;
                _ = &mut over => return farewell(&c),
                r = reader.read_buf(&mut input) => {
                    if !matches!(r, Ok(1..)) {
                        return;
                    }
                }
                _ = c.messages.notified() => {
                    if deliver(&c, backend).is_err() {
                        return;
                    }
                }
                _ = too_late => return,
                reason = out_of_patience(patience) => {
                    let (code, message) = reason;
                    return crate::fatal(&c.out.socket, code, message);
                }
            }
        };
        if matches!(msg, PgWireFrontendMessage::Terminate(_)) {
            return;
        }
        let extended = match client.state() {
            PgWireConnectionState::CopyInProgress(extended) => extended,
            _ => msg.is_extended_query(),
        };
        let last = matches!(msg, PgWireFrontendMessage::CancelRequest(_));
        let ends = !extended || matches!(msg, PgWireFrontendMessage::Sync(_));
        // what is answered by a ReadyForQuery, and Flush
        let push = !extended || matches!(msg, PgWireFrontendMessage::Sync(_) | PgWireFrontendMessage::Flush(_));
        c.busy.store(input.is_empty(), SeqCst);
        let b = || backend.clone();
        let done = tokio::select! {
            biased;
            r = async {
                match (msg, client.state()) {
                    (PgWireFrontendMessage::CopyDone(_), PgWireConnectionState::CopyInProgress(false)) => backend.copy_done(&mut client).await,
                    (msg, _) => process_message(msg, &mut client, b(), b(), b(), b(), b()).await,
                }
            } => r,
            _ = &mut over => {
                if c.refused.load(SeqCst) {
                    let _ = c.out.send(false);
                } else {
                    farewell(&c);
                }
                return;
            }
        };
        c.busy.store(false, SeqCst);
        if let Err(e) = done {
            // Every error that a client gets comes by here. One before a
            // statement runs (Parse, Bind, Describe) ends the transaction
            // as any other does
            let fatal = e.is_fatal();
            if let Some(s) = client.session_extensions().get::<ConnSession>() {
                lock(&s.session).fail();
            }
            if process_error(&mut client, e, extended).await.is_err() || fatal {
                let _ = c.out.send(false);
                return;
            }
        }
        if let Some(s) = client.session_extensions().get::<ConnSession>() {
            let changed = {
                let mut session = lock(&s.session);
                // (a ROLLBACK may have changed it)
                session.enter_encoding();
                if ends && matches!(client.state(), PgWireConnectionState::ReadyForQuery) { session.settings_to_report() } else { vec![] }
            };
            if !changed.is_empty() {
                report_settings(&c, changed);
            }
            if s.state.load(SeqCst) == NEARLY {
                s.idle();
            }
        }
        if (push && c.out.send(false).is_err()) || last {
            return;
        }
        // (after a ReadyForQuery)
        patience = None;
        if matches!(client.state(), PgWireConnectionState::ReadyForQuery)
            && ends
            && let Some(s) = client.session_extensions().get::<ConnSession>()
        {
            patience = lock(&s.session).patience().map(|(d, reason)| (tokio::time::Instant::now() + d, reason));
        }
    }
}

/// idle_session_timeout and idle_in_transaction_session_timeout
async fn out_of_patience(p: Option<(tokio::time::Instant, Reason)>) -> Reason {
    match p {
        Some((at, reason)) => {
            tokio::time::sleep_until(at).await;
            reason
        }
        None => std::future::pending().await,
    }
}

/// The body of a FunctionCall, once all of it is there
fn function_call(input: &mut BytesMut) -> Result<Option<BytesMut>, ()> {
    let Some(len) = input.get(1..5).map(|l| i32::from_be_bytes(l.try_into().expect("four bytes"))) else { return Ok(None) };
    // PQ_LARGE_MESSAGE_LIMIT
    let len = usize::try_from(len).ok().filter(|l| (4..0x3fff_ffff).contains(l)).ok_or(())?;
    if input.len() < len + 1 {
        input.reserve(len + 1 - input.len());
        return Ok(None);
    }
    let mut m = input.split_to(len + 1);
    m.advance(5);
    Ok(Some(m))
}

/// The messages of NOTIFY for a client that waits (HandleNotifyInterrupt()
/// while idle): nothing else is on the way after a ReadyForQuery
fn deliver(c: &Connection, backend: &Backend) -> Result<(), PgError> {
    let Some(sess) = lock(&c.session).as_ref().and_then(Weak::upgrade) else { return Ok(()) };
    // (when it is idle, this is called again)
    if sess.state.load(SeqCst) != crate::IDLE {
        return Ok(());
    }
    loop {
        let more = backend.db.storage.notifications.read(sess.key.0);
        if more.is_empty() {
            return Ok(());
        }
        for n in more {
            c.out.put(PgWireBackendMessage::NotificationResponse(NotificationResponse::new(n.pid, n.channel, n.payload)))?;
        }
        c.out.send(false)?;
    }
}

/// CheckClientConnection(): the statement of a client that is gone is
/// cancelled. The session's own thread is busy with it, so another one looks
pub fn watch(connections: Connections) {
    let run = move || {
        loop {
            std::thread::sleep(Duration::from_millis(100));
            let busy: Vec<Arc<Connection>> = lock(&connections).values().filter(|c| c.busy.load(SeqCst)).cloned().collect();
            for c in busy {
                if c.out.is_closed()
                    && c.busy.load(SeqCst)
                    && let Some(i) = c.out.interrupt.get()
                {
                    i.cancel();
                }
            }
        }
    };
    let _ = std::thread::Builder::new().name("client watch".into()).spawn(run);
}

