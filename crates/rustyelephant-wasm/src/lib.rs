//! The engine for WebAssembly: a database and its one session, called from
//! JavaScript (web/rustyelephant.js). Texts go in and out as UTF-8 in the
//! module's memory; what a query gives is JSON.

use rustyelephant_core::engine::{CopyIo, Database, ExecResult, Session, TxnStatus};
use rustyelephant_core::error::{PgError, PgResult};
use rustyelephant_core::interrupt::{Activity, Backend, free_pid};
use rustyelephant_core::types::Datum;
use std::cell::RefCell;
use std::fmt::Write;
use std::path::Path;
use std::sync::Arc;

/// What statements may use of the stack (stack.rs takes three quarters of
/// it). The browser has a stack of its own for the calls, which is smaller
/// than one can ask for: this has to be reached first.
const STACK: usize = 1 << 20;

struct Open {
    _backend: Backend,
    session: Session,
    db: Arc<Database>,
    on_disk: bool,
}

thread_local! {
    static OPEN: RefCell<Option<Open>> = const { RefCell::new(None) };
    /// the last answer, until the next call
    static ANSWER: RefCell<String> = const { RefCell::new(String::new()) };
}

/// The host calls it once, before anything else
#[cfg(target_family = "wasm")]
#[unsafe(no_mangle)]
pub extern "C" fn _initialize() {
    unsafe extern "C" {
        fn __wasm_call_ctors();
    }
    // SAFETY: the linker makes it, and it is called once
    unsafe { __wasm_call_ctors() }
}

/// Memory for a text of this length; re_open() and re_query() free it
#[unsafe(no_mangle)]
pub extern "C" fn re_alloc(len: usize) -> *mut u8 {
    Box::into_raw(vec![0u8; len].into_boxed_slice()).cast()
}

/// # Safety
/// `ptr` is from re_alloc(len) and not used again
unsafe fn text(ptr: *mut u8, len: usize) -> String {
    let b = unsafe { Box::from_raw(std::ptr::slice_from_raw_parts_mut(ptr, len)) };
    String::from_utf8_lossy(&b).into_owned()
}

/// Open the data directory of this name, or a database in memory if it is
/// empty. The length of the answer: {} or {"error": ...}
///
/// # Safety
/// `ptr` is from re_alloc(len) and not used again
#[unsafe(no_mangle)]
pub unsafe extern "C" fn re_open(ptr: *mut u8, len: usize) -> usize {
    let dir = unsafe { text(ptr, len) };
    rustyelephant_core::stack::set_stack_size(STACK);
    rustyelephant_core::stack::set_stack_base();
    let dir = (!dir.is_empty()).then_some(Path::new(&dir));
    let opened = close().and_then(|()| {
        let db = Database::open("postgres", dir, Default::default())?;
        Ok((session(&db)?, db))
    });
    answer(match opened {
        Ok(((session, backend), db)) => {
            OPEN.with(|o| *o.borrow_mut() = Some(Open { _backend: backend, session, db, on_disk: dir.is_some() }));
            "{}".into()
        }
        Err(e) => format!("{{\"error\":{}}}", error(&e)),
    })
}

/// Write a checkpoint and close the database. The length of the answer
#[unsafe(no_mangle)]
pub extern "C" fn re_close() -> usize {
    answer(match close() {
        Ok(()) => "{}".into(),
        Err(e) => format!("{{\"error\":{}}}", error(&e)),
    })
}

/// The superuser's session, set up as the server does it (log_in()): its
/// locks are told from others' by its pid, and pg_stat_activity shows it.
fn session(db: &Arc<Database>) -> PgResult<(Session, Backend)> {
    let login = rustyelephant_core::roles::admit(db, "postgres", 0)?;
    let mut s = Session::new(db.clone(), "postgres");
    s.info.pid = free_pid();
    let activity = Arc::new(Activity::new(s.info.pid, login.oid, None));
    let _ = activity.number.set(s.number());
    s.info.activity = activity.clone();
    s.logged_in(&login);
    let backend = Backend::register(&s.interrupt, activity);
    Ok((s, backend))
}

fn close() -> PgResult<()> {
    match OPEN.with(|o| o.borrow_mut().take()) {
        Some(Open { session, db, on_disk, .. }) => {
            drop(session);
            if on_disk { db.close() } else { Ok(()) }
        }
        None => Ok(()),
    }
}

/// Run statements as a simple query does. Of each result at most `max_rows`
/// rows are in the answer (0: all). The length of the answer:
/// {"results": [{"columns": [{"name", "type"}] | null, "rows": [[text | null]],
/// "rowCount", "tag", "notices": [{"severity", "message"}]}], "error": null |
/// {"code", "message", "detail", "hint", "position", "context"}, "status":
/// "idle" | "transaction" | "failed", "notices", "notifications": [{"pid",
/// "channel", "payload"}]}: what NOTIFY has sent to the channels of LISTEN
///
/// # Safety
/// `ptr` is from re_alloc(len) and not used again
#[unsafe(no_mangle)]
pub unsafe extern "C" fn re_query(ptr: *mut u8, len: usize, max_rows: usize) -> usize {
    let sql = unsafe { text(ptr, len) };
    let max = if max_rows == 0 { usize::MAX } else { max_rows };
    rustyelephant_core::stack::set_stack_base();
    answer(OPEN.with(|o| match &mut *o.borrow_mut() {
        Some(o) => query(&mut o.session, &sql, max),
        None => format!("{{\"results\":[],\"error\":{},\"status\":\"idle\"}}", error(&PgError::new("08003", "no database is open"))),
    }))
}

/// Where the last answer is
#[unsafe(no_mangle)]
pub extern "C" fn re_answer() -> *const u8 {
    ANSWER.with(|a| a.borrow().as_ptr())
}

fn answer(s: String) -> usize {
    ANSWER.with(|a| {
        let n = s.len();
        *a.borrow_mut() = s;
        n
    })
}

fn query(s: &mut Session, sql: &str, max: usize) -> String {
    let (mut out, mut failed) = (String::from("{\"results\":["), None);
    for r in s.execute_sql(sql) {
        let r = r.and_then(|r| {
            if matches!(r.copy, Some(CopyIo::In { .. })) {
                return Err(s.copy_in_fail("there is no client to send the data"));
            }
            result(&r, max)
        });
        match r {
            Ok(r) => {
                if !out.ends_with('[') {
                    out.push(',');
                }
                out.push_str(&r);
            }
            Err(e) => failed = Some(e),
        }
    }
    out.push_str("],\"notices\":");
    notices(&mut out, &s.take_notices());
    let status = match s.transaction_status() {
        TxnStatus::Idle => "idle",
        TxnStatus::InBlock => "transaction",
        TxnStatus::Failed => "failed",
    };
    out.push_str(",\"notifications\":[");
    loop {
        let more = s.notifications();
        if more.is_empty() {
            break;
        }
        for n in more {
            if !out.ends_with('[') {
                out.push(',');
            }
            let _ = write!(out, "{{\"pid\":{},\"channel\":", n.pid);
            string(&mut out, &n.channel);
            out.push_str(",\"payload\":");
            string(&mut out, &n.payload);
            out.push('}');
        }
    }
    out.push(']');
    let _ = write!(out, ",\"error\":{},\"status\":\"{status}\"}}", failed.map_or("null".into(), |e| error(&e)));
    out
}

fn result(r: &ExecResult, max: usize) -> PgResult<String> {
    let mut out = String::from("{\"columns\":");
    let mut n = 0;
    let mut rows = String::new();
    let mut add = |row: &[Datum]| {
        if n < max {
            rows.push_str(if n == 0 { "[" } else { ",[" });
            for (i, d) in row.iter().enumerate() {
                if i > 0 {
                    rows.push(',');
                }
                match d.to_text() {
                    Some(t) => string(&mut rows, &t),
                    None => rows.push_str("null"),
                }
            }
            rows.push(']');
        }
        n += 1;
    };
    if let Some(CopyIo::Out { data, .. }) = &r.copy {
        out.push_str("[{\"name\":\"copy\",\"type\":\"text\"}]");
        for line in data {
            add(&[Datum::Text(String::from_utf8_lossy(line).trim_end_matches('\n').to_string())]);
        }
    } else {
        match &r.columns {
            Some(c) => {
                out.push('[');
                for (i, c) in c.iter().enumerate() {
                    out.push_str(if i == 0 { "{\"name\":" } else { ",{\"name\":" });
                    string(&mut out, &c.name);
                    out.push_str(",\"type\":");
                    string(&mut out, &c.ty.name());
                    out.push('}');
                }
                out.push(']');
            }
            None => out.push_str("null"),
        }
        r.rows.iter().for_each(|row| add(row));
        if let Some(s) = &r.stored {
            s.0.lock().unwrap_or_else(|e| e.into_inner()).each(&mut |_, row| {
                add(row);
                Ok(true)
            })?;
        }
    }
    let _ = write!(out, ",\"rows\":[{rows}],\"rowCount\":{n},\"tag\":");
    string(&mut out, &r.tag);
    out.push_str(",\"notices\":");
    notices(&mut out, &r.notices);
    out.push('}');
    Ok(out)
}

fn notices(out: &mut String, list: &[(&'static str, String)]) {
    out.push('[');
    for (i, (severity, message)) in list.iter().enumerate() {
        out.push_str(if i == 0 { "{\"severity\":" } else { ",{\"severity\":" });
        string(out, severity);
        out.push_str(",\"message\":");
        string(out, message);
        out.push('}');
    }
    out.push(']');
}

fn error(e: &PgError) -> String {
    let mut out = String::from("{\"code\":");
    string(&mut out, e.sqlstate);
    out.push_str(",\"message\":");
    string(&mut out, &e.message);
    for (name, v) in [("detail", &e.detail), ("hint", &e.hint), ("context", &e.context)] {
        let _ = write!(out, ",\"{name}\":");
        match v {
            Some(v) => string(&mut out, v),
            None => out.push_str("null"),
        }
    }
    let _ = write!(out, ",\"position\":{}}}", e.position.map_or("null".into(), |p| p.to_string()));
    out
}

/// A string of JSON
fn string(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c < ' ' => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers() {
        let db = Database::open("postgres", None, Default::default()).unwrap_or_else(|e| panic!("{}", e.message));
        let (mut s, _backend) = session(&db).unwrap_or_else(|e| panic!("{}", e.message));
        let a = query(&mut s, "select 1 as \"a\"\"b\", null::text as n, E'x\\ty' as t", 0);
        assert!(a.contains(r#""columns":[{"name":"a\"b","type":"integer"}"#), "{a}");
        let a = query(&mut s, "select g, null, E'\\t' from generate_series(1, 3) g", 2);
        assert!(a.contains(r#""rows":[["1",null,"\t"],["2",null,"\t"]],"rowCount":3,"tag":"SELECT 3""#), "{a}");
        let a = query(&mut s, "select 1; select 1/0", 10);
        assert!(a.contains(r#""error":{"code":"22012","message":"division by zero""#) && a.contains(r#""tag":"SELECT 1""#), "{a}");
    }
}
