//! SQLite: a database file opened in-process through sqlx (bundled SQLite). No server, so no
//! network, SSH, TLS or users; `read_only` opens the file read-only, which SQLite itself enforces.
//!
//! Cancel and the statement timeout go through SQLite's progress handler: it runs every few
//! thousand VM steps on the connection's worker thread and stops the statement when [`Stop`] says so.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use db_conn::Connection;
use sqlx::sqlite::{SqliteConnectOptions, SqliteConnection, SqliteRow};
use sqlx::{Row, TypeInfo, ValueRef};

use crate::{DbError, Value, value};

/// What the progress handler checks: a cancel request and the running statement's deadline.
/// Shared by the session and its cancel handles.
#[derive(Default)]
pub(crate) struct Stop {
    cancel: AtomicBool,
    deadline: Mutex<Option<Instant>>,
    /// Set by the handler when the deadline stopped the statement (not a cancel).
    timed_out: AtomicBool,
}

impl Stop {
    /// Before a statement: forget an earlier cancel, start the timeout.
    pub(crate) fn arm(&self, timeout: Option<Duration>) {
        self.cancel.store(false, Ordering::SeqCst);
        self.timed_out.store(false, Ordering::SeqCst);
        *self.deadline.lock().unwrap() = timeout.map(|t| Instant::now() + t);
    }

    /// After a statement: catalog reads and the next statement's own checks run without a deadline.
    pub(crate) fn disarm(&self) {
        *self.deadline.lock().unwrap() = None;
    }

    pub(crate) fn cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
    }

    /// The handler: `false` stops the statement.
    fn go_on(&self) -> bool {
        if self.cancel.load(Ordering::SeqCst) {
            return false;
        }
        if self.deadline.lock().unwrap().is_some_and(|d| Instant::now() >= d) {
            self.timed_out.store(true, Ordering::SeqCst);
            return false;
        }
        true
    }

    /// SQLite's bare "interrupted" as the reason it was stopped.
    pub(crate) fn explain(&self, mut e: DbError) -> DbError {
        // SQLITE_INTERRUPT is 9.
        if e.code.as_deref() == Some("9") || e.message == "interrupted" {
            e.message = if self.timed_out.load(Ordering::SeqCst) { "canceling statement due to statement timeout".into() } else { "canceling statement due to user request".into() };
        }
        e
    }
}

/// The file of a SQLite connection.
pub(crate) fn file(c: &Connection) -> Result<&str, DbError> {
    c.database.as_deref().filter(|d| !d.is_empty()).ok_or_else(|| DbError::msg("a SQLite connection needs `database`: the path of the database file"))
}

pub(crate) fn options(c: &Connection) -> Result<SqliteConnectOptions, DbError> {
    let path = file(c)?;
    if path == ":memory:" {
        return Ok(SqliteConnectOptions::new().in_memory(true).read_only(c.read_only));
    }
    // A typo must not leave an empty database behind: the file has to exist.
    if !std::path::Path::new(path).is_file() {
        return Err(DbError::msg(format!("SQLite database file not found: {path}")));
    }
    // sqlx turns foreign keys on by default; the sqlite3 shell and most apps leave them off, and
    // `init_sql` can turn them on (`PRAGMA foreign_keys = ON`).
    Ok(SqliteConnectOptions::new().filename(path).read_only(c.read_only).create_if_missing(false).foreign_keys(false))
}

/// Installs the progress handler that stops statements for `stop`.
pub(crate) async fn watch(conn: &mut SqliteConnection, stop: std::sync::Arc<Stop>) -> Result<(), sqlx::Error> {
    let mut h = conn.lock_handle().await?;
    h.set_progress_handler(1000, move || stop.go_on());
    Ok(())
}

/// Makes SQLite refuse `ATTACH` (and `VACUUM INTO`, which attaches its target) on this connection.
pub(crate) async fn deny_attach(conn: &mut SqliteConnection) -> Result<(), DbError> {
    use std::ffi::{c_char, c_int, c_void};
    /// The first argument of `SQLITE_ATTACH` is the file name, null when it is an expression. A
    /// plain `VACUUM` attaches `''`, a temporary database.
    unsafe extern "C" fn authorize(_: *mut c_void, action: c_int, file: *const c_char, _: *const c_char, _: *const c_char, _: *const c_char) -> c_int {
        // SAFETY: SQLite passes null or a NUL-terminated string.
        let temporary = || !file.is_null() && unsafe { *file } == 0;
        if action == libsqlite3_sys::SQLITE_ATTACH && !temporary() { libsqlite3_sys::SQLITE_DENY } else { libsqlite3_sys::SQLITE_OK }
    }
    let mut h = conn.lock_handle().await.map_err(|e| DbError::from_sqlx(e, 0, 0))?;
    // SAFETY: the handle is locked and open; the callback is a plain function without user data.
    let rc = unsafe { libsqlite3_sys::sqlite3_set_authorizer(h.as_raw_handle().as_ptr(), Some(authorize), std::ptr::null_mut()) };
    if rc == libsqlite3_sys::SQLITE_OK { Ok(()) } else { Err(DbError::msg("SQLite refused the file restriction of an agent's session")) }
}

/// A column's type: the declared one as sqlx names it (`INTEGER`, `TEXT`, `REAL`, `BLOB`,
/// `NUMERIC`, `BOOLEAN`, `DATE`, `TIME`, `DATETIME`; `NULL` for an expression).
pub(crate) fn type_name(t: &sqlx::sqlite::SqliteTypeInfo) -> String {
    t.name().to_string()
}

/// A cell by what it holds (SQLite types values, not columns); `ty` is the column's type.
pub(crate) fn cell(row: &SqliteRow, i: usize, ty: &str) -> Value {
    let raw = match row.try_get_raw(i) {
        Ok(v) if v.is_null() => return Value::Null,
        Ok(v) => v,
        Err(e) => return Value::Other { type_name: ty.into(), text: format!("<{e}>") },
    };
    let held = raw.type_info().name().to_string();
    let r: Result<Value, sqlx::Error> = (|| {
        Ok(match held.as_str() {
            "INTEGER" if ty == "BOOLEAN" => Value::Bool(row.try_get_unchecked::<i64, _>(i)? != 0),
            "INTEGER" => Value::Int(row.try_get_unchecked::<i64, _>(i)?),
            "REAL" => Value::Float(row.try_get_unchecked::<f64, _>(i)?),
            "BLOB" => Value::Bytes(row.try_get_unchecked::<Vec<u8>, _>(i)?),
            _ => {
                let s = row.try_get_unchecked::<String, _>(i)?;
                if matches!(ty, "DATE" | "TIME" | "DATETIME") { Value::DateTime(s) } else { value::mysql_text(s) }
            }
        })
    })();
    r.unwrap_or_else(|e| Value::Other { type_name: ty.into(), text: format!("<undecodable: {e}>") })
}

/// The storage class a value was read as, for a column whose type the statement doesn't declare.
pub(crate) fn held_type(v: &Value) -> Option<&'static str> {
    Some(match v {
        Value::Int(_) | Value::Bool(_) => "INTEGER",
        Value::Float(_) => "REAL",
        Value::Bytes(_) => "BLOB",
        Value::Text(_) | Value::Json(_) | Value::DateTime(_) => "TEXT",
        _ => return None,
    })
}
