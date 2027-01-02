//! The FunctionCall message (src/backend/tcop/fastpath.c): a client calls a
//! function by its oid. libpq's functions for large objects do that, and so
//! do psql's \\lo_import and pg_dump.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use std::sync::Arc;

use bytes::{Buf, BufMut, BytesMut};
use futures::{Sink, SinkExt};
use pgwire::api::ClientInfo;
use pgwire::error::{PgWireError, PgWireResult};
use pgwire::messages::PgWireBackendMessage;
use rustyelephant_core::types::{DataType, Datum, datum_from_text};
use rustyelephant_core::{ExecResult, PgError, PgResult, TxnStatus};

use crate::connection::Connection;
use crate::{Backend, caught, datum_send, lock, send_notices, send_ready_for_query, to_wire_error, value_recv, wire_status};

struct Call {
    function: u32,
    /// of each argument, or one for all of them
    formats: Vec<i16>,
    args: Vec<Option<Vec<u8>>>,
    result: i16,
}

/// The parts of the message; None: it is too short
fn parse(m: &mut BytesMut) -> Option<Call> {
    let function = m.try_get_u32().ok()?;
    let n = m.try_get_i16().ok()?;
    let formats = (0..n).map(|_| m.try_get_i16().ok()).collect::<Option<_>>()?;
    let n = m.try_get_i16().ok()?;
    let mut args = vec![];
    for _ in 0..n {
        let len = m.try_get_i32().ok()?;
        args.push(match usize::try_from(len) {
            Ok(len) if m.len() >= len => Some(m.split_to(len).to_vec()),
            Ok(_) => return None,
            Err(_) => None,
        });
    }
    let result = m.try_get_i16().ok()?;
    Some(Call { function, formats, args, result })
}

/// parse_fcall_arguments()
fn arguments(c: &Call, types: &[DataType]) -> PgResult<Vec<Datum>> {
    let wrong = |m: String| PgError::new("08P01", m);
    if c.args.len() != types.len() {
        return Err(wrong(format!("function call message contains {} arguments but function requires {}", c.args.len(), types.len())));
    }
    if c.formats.len() > 1 && c.formats.len() != c.args.len() {
        return Err(wrong(format!("function call message contains {} argument formats but {} arguments", c.formats.len(), c.args.len())));
    }
    let one = |(k, (v, ty)): (usize, (&Option<Vec<u8>>, &DataType))| {
        let Some(v) = v else { return Ok(Datum::Null) };
        match c.formats.get(k).or(c.formats.first()).copied().unwrap_or(0) {
            0 => {
                let s = rustyelephant_core::encoding::from_client(v)?;
                datum_from_text(&s, ty)
            }
            1 => match ty {
                DataType::Bytea => Some(Datum::Bytea(Arc::new(v.clone()))),
                ty => value_recv(ty, v),
            }
            .ok_or_else(|| PgError::new("22P03", format!("incorrect binary data format in function argument {}", k + 1))),
            f => Err(PgError::new("22023", format!("unsupported format code: {f}"))),
        }
    };
    c.args.iter().zip(types).enumerate().map(one).collect()
}

/// SendFunctionResult(): FunctionCallResponse
fn answer(d: &Datum, format: i16, out: &mut BytesMut) -> PgResult<()> {
    let value = match format {
        0 => d.to_text().map(|s| rustyelephant_core::encoding::to_client(&s).map(|b| b.into_owned())).transpose()?,
        1 => datum_send(d)?,
        f => return Err(PgError::new("22023", format!("unsupported format code: {f}"))),
    };
    out.put_u8(b'V');
    match value {
        Some(v) => {
            out.put_i32(8 + v.len() as i32);
            out.put_i32(v.len() as i32);
            out.put_slice(&v);
        }
        None => {
            out.put_i32(8);
            out.put_i32(-1);
        }
    }
    Ok(())
}

pub async fn handle<C>(client: &mut C, backend: &Arc<Backend>, c: &Connection, mut message: BytesMut) -> PgWireResult<()>
where
    C: ClientInfo + Sink<PgWireBackendMessage> + Unpin + Send + Sync,
    C::Error: std::fmt::Debug,
    PgWireError: From<<C as Sink<PgWireBackendMessage>>::Error>,
{
    let sess = backend.session_for_statement(client);
    sess.alive().await;
    let (result, status) = {
        let result = caught(|| -> PgResult<(ExecResult, i16)> {
            let call = parse(&mut message).ok_or_else(|| PgError::new("08P01", "insufficient data left in message"))?;
            let r = lock(&sess.session).call_function(call.function, |types| arguments(&call, types))?;
            sess.set_output_ctx();
            Ok((r, call.result))
        });
        (result?, lock(&sess.session).transaction_status())
    };
    sess.alive().await;
    let sent = match result {
        Ok((mut r, format)) => {
            send_notices(client, &r.notices).await?;
            client.flush().await?;
            let d = r.rows.pop().and_then(|mut r| r.pop()).unwrap_or(Datum::Null);
            answer(&d, format, &mut c.out.buffer())
        }
        Err(mut e) => {
            if let Some(x) = &mut e.extra {
                send_notices(client, &std::mem::take(&mut x.notices)).await?;
            }
            Err(e)
        }
    };
    if let Err(e) = sent {
        client.feed(PgWireBackendMessage::ErrorResponse(to_wire_error(e).into())).await?;
    }
    client.set_transaction_status(wire_status(status));
    let idle = matches!(status, TxnStatus::Idle);
    if idle {
        backend.send_notifications(client, &sess).await?;
    }
    send_ready_for_query(client, wire_status(status)).await?;
    if idle {
        sess.idle();
    }
    Ok(())
}
