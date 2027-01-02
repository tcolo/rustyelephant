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
use pgwire::messages::{PgWireBackendMessage, PgWireFrontendMessage};
use pgwire::tokio::server::{MaybeTls, negotiate_tls, process_error, process_message};
use rustyelephant_core::PgError;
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
        m.encode(&mut self.buffer()).map_err(|e| PgError::new("XX000", e.to_string()))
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
        b.extend_from_slice(data);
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
        // what is answered by a ReadyForQuery, and Flush
        let push = !extended || matches!(msg, PgWireFrontendMessage::Sync(_) | PgWireFrontendMessage::Flush(_));
        let synced = matches!(msg, PgWireFrontendMessage::Sync(_));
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
        if let Some(s) = client.session_extensions().get::<ConnSession>()
            && s.state.load(SeqCst) == NEARLY
        {
            s.idle();
        }
        if (push && c.out.send(false).is_err()) || last {
            return;
        }
        // (after a ReadyForQuery)
        patience = None;
        if matches!(client.state(), PgWireConnectionState::ReadyForQuery)
            && (!extended || synced)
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

