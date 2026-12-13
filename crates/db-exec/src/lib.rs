//! Sessions and query execution on sqlx: paging / sorting / filter wrapper, cancel, value types.
//!
//! One live connection per [`Session`] (no pool), so `SET`, temp tables and transactions persist
//! between runs. Async, but needs a tokio runtime (sqlx); cancel a run with [`CancelHandle`], not
//! by dropping the future.
//!
//! SQLite files open in-process (see `lite`): the same paging, filters and safety checks.
//!
//! Notices: MySQL warnings are read with `SHOW WARNINGS` after non-query statements. Postgres
//! `NOTICE`s are not reachable (sqlx only logs them), so `notices` stays empty for Postgres.

mod es;
mod export;
pub mod history;
mod import;
mod lite;
pub mod plan;
mod mongo;
mod schema;
mod source;
// Used by the session wiring (next step); standalone until then.
mod tunnel;
mod value;
mod wrap;

use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use db_conn::{Connection, Driver, Socket, SslMode};
use std::path::PathBuf;
use futures_util::{Stream, StreamExt};
use sql_split::{Dialect, Kind};
use sqlx::mysql::{MySqlConnectOptions, MySqlConnection, MySqlRow, MySqlSslMode};
use sqlx::postgres::types::Oid;
use sqlx::postgres::{PgConnectOptions, PgConnection, PgDatabaseError, PgErrorPosition, PgRow, PgSslMode};
use sqlx::sqlite::{SqliteConnectOptions, SqliteConnection, SqliteRow};
use sqlx::types::chrono;
use sqlx::{AssertSqlSafe, SqlSafeStr as _, Column as _, ConnectOptions as _, Connection as _, Either, Executor, Row, Statement, TypeInfo, ValueRef};

pub use schema::{ColumnInfo, ForeignKey, Index, Schema, is_system_database, SchemaNode, Table, TableKind};
pub use source::{Source, SourceTable};
pub use value::Value;
pub use import::{CsvColumn, CsvImport, CsvPreview, csv_mapping, csv_preview};
pub use export::{ExportError, ExportFormat, PartFile, Writer, csv_field};
pub use wrap::{Cond, Op, Page, parse_filter, quote_ident, strip, wrap};

/// Default for [`Session::max_rows`].
pub const MAX_ROWS: usize = 10_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Column {
    pub name: String,
    /// Postgres: `int8`, `jsonb`, `varchar`, `int4[]`; MySQL: `BIGINT`, `JSON`, `VARCHAR`.
    pub type_name: String,
}

#[derive(Debug, Clone)]
pub struct Outcome {
    pub columns: Vec<Column>,
    pub rows: Vec<Vec<Value>>,
    /// The server paged this query (wrapper or appended `LIMIT`); `false` for statements that
    /// cannot be paged, and for queries run unwrapped because their column names repeat
    /// (sorting and filters are then local or off, see `notices`).
    pub wrapped: bool,
    /// Wrapped queries only: a row beyond the page exists.
    pub has_more: bool,
    /// Unwrapped statements only: rows were cut at `max_rows`.
    pub truncated: bool,
    /// Set for statements that are neither SELECT-like nor SHOW / EXPLAIN (DML, DDL).
    pub rows_affected: Option<u64>,
    pub notices: Vec<String>,
    /// What was sent to the server (the wrapper for pages).
    pub executed_sql: String,
    /// Bind parameters of `executed_sql`.
    pub params: Vec<String>,
    pub in_transaction: bool,
    pub duration: Duration,
    /// Elasticsearch: the whole JSON response (hits wrapper, aggregations, shards); MongoDB: the
    /// documents (or the command's answer) as extended JSON. For the result panel's Raw view;
    /// `None` for SQL.
    pub raw: Option<serde_json::Value>,
}

/// Safe to expose to an agent. Driver text, codes, targets and setup SQL stay local.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ConnectReason {
    Timeout,
    Refused,
    HostNotFound,
    Authentication,
    Tls,
    UnknownDatabase,
    InitSql,
    #[default]
    Other,
}

impl ConnectReason {
    pub fn label(self) -> &'static str {
        match self {
            Self::Timeout => "timeout",
            Self::Refused => "connection refused",
            Self::HostNotFound => "host not found",
            Self::Authentication => "authentication failed",
            Self::Tls => "TLS error",
            Self::UnknownDatabase => "unknown database",
            Self::InitSql => "init_sql failed",
            Self::Other => "other (check the connection in Siesta)",
        }
    }

    fn database(state: &str, mysql_number: Option<u16>) -> Option<Self> {
        match (state, mysql_number) {
            ("3D000", _) | (_, Some(1049)) => Some(Self::UnknownDatabase),
            (_, Some(1045)) => Some(Self::Authentication),
            _ if state.len() == 5 && state.starts_with("28") => Some(Self::Authentication),
            _ => None,
        }
    }

    fn io(e: &std::io::Error) -> Self {
        match e.kind() {
            std::io::ErrorKind::ConnectionRefused => Self::Refused,
            std::io::ErrorKind::TimedOut => Self::Timeout,
            _ => Self::network(&e.to_string()),
        }
    }

    // Some resolvers and wrapped transport errors expose only a diagnostic.
    fn network(message: &str) -> Self {
        let text = message.to_ascii_lowercase();
        let has = |terms: &[&str]| terms.iter().any(|t| text.contains(t));
        if has(&["connection refused"]) {
            Self::Refused
        } else if has(&["failed to lookup address", "name or service not known", "nodename nor servname", "dns error", "could not resolve host"]) {
            Self::HostNotFound
        } else if has(&["invalid peer certificate", "certificate verify failed", "tls handshake", "tls error", "handshakefailure"]) {
            Self::Tls
        } else if has(&["timed out", "connection timeout"]) {
            Self::Timeout
        } else {
            Self::Other
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DbError {
    /// None for ordinary SQL errors. A transport failure may need redaction even
    /// when retrying the operation would be unsafe (`connection_lost` is false).
    pub connect_reason: Option<ConnectReason>,
    /// SQLSTATE (Postgres and MySQL); SQLite's extended result code.
    pub code: Option<String>,
    pub message: String,
    pub detail: Option<String>,
    pub hint: Option<String>,
    /// Postgres: 1-based char position inside the statement text passed to `run`
    /// (mapped back through the page wrapper); `None` when it falls outside that text.
    pub position: Option<usize>,
    /// The connection is gone (I/O error, server shutdown / terminate).
    pub connection_lost: bool,
    /// Refused by siesta itself, not sent (the `read_only` guard).
    pub refused: bool,
}

impl fmt::Display for DbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.code {
            Some(c) => write!(f, "{c}: {}", self.message),
            None => f.write_str(&self.message),
        }
    }
}

impl std::error::Error for DbError {}

impl DbError {
    fn msg(message: impl Into<String>) -> Self {
        DbError { message: message.into(), ..Default::default() }
    }

    /// The original connection is already gone, even if re-opening failed during setup.
    fn reconnect_failed(self) -> Self {
        Self { connection_lost: true, ..self }
    }

    /// `prefix` chars precede the user's text in the sent SQL; the user's text is `len` chars long.
    fn from_sqlx(e: sqlx::Error, prefix: usize, len: usize) -> Self {
        let mut out = DbError::msg(e.to_string());
        match &e {
            sqlx::Error::Io(e) => {
                out.connection_lost = true;
                out.connect_reason = Some(ConnectReason::io(e));
            }
            sqlx::Error::Tls(_) => {
                out.connection_lost = true;
                out.connect_reason = Some(ConnectReason::Tls);
            }
            sqlx::Error::WorkerCrashed => out.connection_lost = true,
            sqlx::Error::Database(d) => {
                out.message = d.message().to_string();
                out.code = d.code().map(|c| c.into_owned());
                if let Some(pg) = d.try_downcast_ref::<PgDatabaseError>() {
                    out.detail = pg.detail().map(str::to_string);
                    out.hint = pg.hint().map(str::to_string);
                    out.position = match pg.position() {
                        // One past the end is "at end of input": the newline after the statement.
                        Some(PgErrorPosition::Original(p)) if p > prefix && p <= prefix + len + 1 => Some(p - prefix),
                        _ => None,
                    };
                }
                let code = out.code.as_deref().unwrap_or("");
                out.connection_lost = matches!(code, "57P01" | "57P02" | "57P03") || code.starts_with("08");
            }
            _ => {}
        }
        out
    }
}

enum Conn {
    Pg(PgConnection),
    My(MySqlConnection),
    Es(es::Es),
    Mongo(mongo::Mongo),
    Lite(SqliteConnection),
}

enum Opts {
    Pg(PgConnectOptions),
    My(MySqlConnectOptions),
    /// The base url, and what a cancel wakes to drop the request in flight.
    Es(String, Arc<tokio::sync::Notify>),
    /// `host:port` (or the url without its password) for messages, and the cancel's wake-up.
    Mongo(String, Arc<tokio::sync::Notify>),
    /// The file, and what its progress handler checks (cancel, timeout).
    Lite(SqliteConnectOptions, Arc<lite::Stop>),
}

/// What a session (and its cancel handles) connect with: the options, the SSH tunnel they go
/// through (the last `Arc` drop ends it) and how to name the target in messages.
struct Live {
    opts: Opts,
    /// Held for its `Drop`: the last owner ends `ssh`.
    _tunnel: Option<Arc<tunnel::Tunnel>>,
    via: Option<Via>,
}

/// An SSH hop: the destination as typed, and the server `host:port` as the SSH server sees it.
#[derive(Clone)]
struct Via {
    dest: String,
    remote: String,
}

impl Live {
    /// Names the server for messages: `host:port`, with `via SSH <dest>` through a tunnel.
    fn target(&self) -> Option<String> {
        match &self.via {
            Some(v) => Some(format!("{} via SSH {}", v.remote, v.dest)),
            None => self.opts.target(),
        }
    }
}

/// The cell a [`Session`] shares with its [`CancelHandle`]s: [`Session::reopen`] puts the new
/// [`Live`] in it, so a handle never connects to the port of a dead tunnel.
type LiveCell = Arc<Mutex<Arc<Live>>>;

const NO_SOCKET_WITH_SSH: &str = "`ssh` and `socket` can't be combined: an SSH tunnel forwards a TCP port. Remove one of them";

fn verify_name_refusal(mode: &str) -> DbError {
    DbError::msg(format!("{mode} checks the server name, which is `127.0.0.1` through an SSH tunnel: use `verify-ca` (the certificate is still checked against the CA)"))
}

/// `(host, port)` an SSH server must reach for a Postgres connection; refuses what a tunnel breaks.
fn pg_remote(o: &PgConnectOptions) -> Result<(String, u16), DbError> {
    if o.get_socket().is_some() || o.get_host().starts_with('/') {
        return Err(DbError::msg(NO_SOCKET_WITH_SSH));
    }
    if matches!(o.get_ssl_mode(), PgSslMode::VerifyFull) {
        return Err(verify_name_refusal("`ssl.mode = verify-full`"));
    }
    Ok((o.get_host().to_string(), o.get_port()))
}

/// [`pg_remote`] for MySQL / MariaDB.
fn mysql_remote(o: &MySqlConnectOptions) -> Result<(String, u16), DbError> {
    if o.get_socket().is_some() || o.get_host().starts_with('/') {
        return Err(DbError::msg(NO_SOCKET_WITH_SSH));
    }
    if matches!(o.get_ssl_mode(), MySqlSslMode::VerifyIdentity) {
        return Err(verify_name_refusal("`ssl.mode = verify-full` (`VERIFY_IDENTITY`)"));
    }
    Ok((o.get_host().to_string(), o.get_port()))
}

impl Opts {
    /// The server as the SSH server must reach it.
    async fn remote(&self, c: &Connection) -> Result<(String, u16), DbError> {
        match self {
            Opts::Pg(o) => pg_remote(o),
            Opts::My(o) => mysql_remote(o),
            Opts::Es(base, _) => es::remote(base),
            Opts::Mongo(..) => mongo::remote(c).await,
            Opts::Lite(..) => Err(DbError::msg("`ssh` does not apply to a SQLite file: it opens on this computer")),
        }
    }

    /// The options with the server replaced by the tunnel's local port (Postgres, MySQL); the
    /// Elasticsearch and MongoDB clients take the port when they open.
    fn through(self, local: Option<u16>) -> Opts {
        let Some(port) = local else { return self };
        match self {
            Opts::Pg(o) => Opts::Pg(o.host("127.0.0.1").port(port)),
            Opts::My(o) => Opts::My(o.host("127.0.0.1").port(port)),
            other => other,
        }
    }
}

/// Default connect timeout (setting `run.connect_timeout_ms`).
pub const CONNECT_TIMEOUT: Duration = Duration::from_millis(10_000);

impl Opts {
    /// `host:port` of the effective connection; `None` for a unix socket.
    fn target(&self) -> Option<String> {
        let (host, port, socket) = match self {
            Opts::Pg(o) => (o.get_host(), o.get_port(), o.get_socket().is_some()),
            Opts::My(o) => (o.get_host(), o.get_port(), o.get_socket().is_some()),
            Opts::Es(base, _) | Opts::Mongo(base, _) => return Some(base.clone()),
            Opts::Lite(o, _) => return Some(o.get_filename().display().to_string()),
        };
        (!socket && !host.starts_with('/')).then(|| format!("{host}:{port}"))
    }
}

/// The error of a connection attempt that got no answer in time (counts as a lost connection).
fn connect_timeout_error(target: Option<&str>, timeout: Duration) -> DbError {
    let ms = timeout.as_millis();
    let secs = if ms.is_multiple_of(1000) { (ms / 1000).to_string() } else { format!("{:.1}", ms as f64 / 1000.0) };
    DbError {
        connect_reason: Some(ConnectReason::Timeout),
        message: format!(
            "No response from {} within {secs} s. Check the driver and port (Postgres usually listens on 5432, MySQL / MariaDB on 3306, Elasticsearch on 9200, MongoDB on 27017).",
            target.unwrap_or("the server")
        ),
        connection_lost: true,
        ..Default::default()
    }
}

/// Bounds a whole connection attempt: a server that speaks another protocol never answers the handshake.
async fn within<T>(target: Option<String>, timeout: Duration, f: impl Future<Output = Result<T, DbError>>) -> Result<T, DbError> {
    tokio::time::timeout(timeout, f).await.unwrap_or_else(|_| Err(connect_timeout_error(target.as_deref(), timeout)))
}

/// Cancels the running statement of a session from a separate short connection.
/// The session stays usable (the cancelled run fails with SQLSTATE `57014` / `70100`).
/// It follows the session's live connection: after an automatic reconnect it targets the new
/// backend, and while the connection is being reopened it does nothing (the old id may be reused).
/// It acts only when the server still shows this session's [`Target`] under that id.
#[derive(Clone)]
pub struct CancelHandle {
    opts: LiveCell,
    target: Arc<Mutex<Target>>,
    connect_timeout: Duration,
}

/// What a cancel must find on the server before it acts: the backend id plus a tag the server
/// reports for it. Postgres: that backend's `application_name`, unique per connection
/// ([`pg_options`]). MySQL / MariaDB: server identity and the connection's client `HOST`
/// (host:port). Behind a pooler or load balancer the same id can be another client's connection.
#[derive(Clone, Default)]
struct Target {
    /// `pg_backend_pid()` / `CONNECTION_ID()`; 0 = no live connection.
    id: u64,
    tag: String,
}

/// The [`Target`] tag of MySQL connection `?`, from any connection to the same server.
const MY_TAG: &str = "SELECT CONCAT_WS('/', @@hostname, @@port, @@server_id, HOST) FROM information_schema.PROCESSLIST WHERE ID = ?";

impl CancelHandle {
    pub async fn cancel(&self) -> Result<(), DbError> {
        // The session's current options (after a reopen: the new ones, through the new tunnel).
        let live = self.opts.lock().unwrap().clone();
        if let Opts::Es(_, abort) | Opts::Mongo(_, abort) = &live.opts {
            abort.notify_waiters();
            return Ok(());
        }
        if let Opts::Lite(_, stop) = &live.opts {
            stop.cancel();
            return Ok(());
        }
        let Target { id, tag } = self.target.lock().unwrap().clone();
        if id == 0 {
            return Ok(());
        }
        let e = |e| DbError::from_sqlx(e, 0, 0);
        let other = || DbError::msg(format!("Nothing cancelled: server connection {id} no longer belongs to this session (a pooler or load balancer in between?)"));
        within(live.target(), self.connect_timeout, async {
            match &live.opts {
                Opts::Pg(o) => {
                    let mut c = PgConnection::connect_with(o).await.map_err(e)?;
                    // Check and cancel in one statement.
                    let hit = sqlx::query("SELECT pg_cancel_backend(pid) FROM pg_stat_activity WHERE pid = $1 AND application_name = $2")
                        .bind(id as i32)
                        .bind(&tag)
                        .fetch_optional(&mut c)
                        .await
                        .map_err(e)?;
                    let _ = c.close().await;
                    hit.ok_or_else(other)?;
                }
                Opts::My(o) => {
                    let mut c = MySqlConnection::connect_with(o).await.map_err(e)?;
                    // ponytail: check, then KILL: MySQL has no atomic form; the gap is one round trip.
                    let now: Option<String> = sqlx::query_scalar(MY_TAG).bind(id).fetch_optional(&mut c).await.map_err(e)?;
                    if now.as_deref() != Some(tag.as_str()) {
                        let _ = c.close().await;
                        return Err(other());
                    }
                    sqlx::raw_sql(AssertSqlSafe(format!("KILL QUERY {id}"))).execute(&mut c).await.map_err(e)?;
                    let _ = c.close().await;
                }
                Opts::Es(..) | Opts::Mongo(..) | Opts::Lite(..) => {}
            }
            Ok(())
        })
        .await
    }
}

pub struct Session {
    conn: Conn,
    /// Shared with the [`CancelHandle`]s; replaced by [`Session::reopen`].
    opts: LiveCell,
    spec: Connection,
    /// Shared with the [`CancelHandle`]s; id 0 while there is no live connection.
    target: Arc<Mutex<Target>>,
    in_tx: bool,
    /// MySQL `SET autocommit = 0`: every statement belongs to an open transaction.
    autocommit_off: bool,
    /// MariaDB (not MySQL): it has `max_statement_time` instead of `max_execution_time`.
    mariadb: bool,
    /// Wanted statement timeout; `timeout_applied` is what the server has.
    timeout_ms: Option<u64>,
    timeout_applied: Option<u64>,
    /// An agent on a `protected` connection: the statement timeout is re-applied before every
    /// statement and the agent's own attempts to change it are refused. Set by the caller.
    pub lock_timeout: bool,
    /// An agent's session ([`Session::restrict_agent`]).
    agent: bool,
    /// The first change opens a transaction, which stays open until it is ended
    /// ([`Session::end_transaction`], or a written `COMMIT` / `ROLLBACK`).
    pub manual_commit: bool,
    pg_types: HashMap<u32, String>,
    connect_timeout: Duration,
    /// Row cap for statements that cannot be wrapped (default [`MAX_ROWS`]).
    pub max_rows: usize,
}

/// The Unix socket to use (Postgres: folder, MySQL: file): the typed path, or the detected one.
fn socket_path(c: &Connection) -> Result<Option<PathBuf>, DbError> {
    match &c.socket {
        None => Ok(None),
        Some(Socket::Path(p)) => Ok(Some(PathBuf::from(p))),
        Some(Socket::Auto) => db_conn::detect_socket(c.driver, c.port).map(Some).ok_or_else(|| {
            let name = if c.driver == Driver::Postgres { "Postgres" } else { "MySQL / MariaDB" };
            DbError::msg(format!("No Unix socket found for {name} (looked in {}); type its path in the connection form", db_conn::socket_candidates(c.driver).join(", ")))
        }),
    }
}

/// Removes the `PG*` variables sqlx would read into every Postgres connection (password, host
/// address, TLS mode, client certificate, options): a connection is only what its file says.
///
/// # Safety
/// Changes the process environment: call at the start of `main`, before any thread exists.
pub unsafe fn forget_pg_env() {
    let pg: Vec<_> = std::env::vars_os().map(|(k, _)| k).filter(|k| k.to_str().is_some_and(|k| k.starts_with("PG"))).collect();
    for k in pg {
        unsafe { std::env::remove_var(k) };
    }
}

fn pg_options(c: &Connection) -> Result<PgConnectOptions, DbError> {
    let mut o = match &c.url {
        Some(u) => u.parse::<PgConnectOptions>().map_err(|e| DbError::msg(format!("invalid url: {e}")))?,
        None => PgConnectOptions::new(),
    };
    if let Some(dir) = socket_path(c)? {
        // A folder: sqlx connects to `<dir>/.s.PGSQL.<port>`.
        o = o.socket(dir);
    } else if let Some(h) = &c.host {
        o = o.host(h);
    } else if c.ssh.is_some() && c.url.is_none() {
        // sqlx's default host is a local socket when one exists; a tunnel needs a TCP host.
        o = o.host("localhost");
    }
    if let Some(p) = c.port {
        o = o.port(p);
    }
    if let Some(d) = &c.database {
        o = o.database(d);
    }
    if let Some(u) = &c.user {
        o = o.username(u);
    } else if matches!(o.get_username(), "" | "anonymous" | "unknown") {
        // sqlx falls back to a stub name when it can't read the OS user: use the real one like libpq.
        o = o.username(&db_conn::os_user());
    }
    if let Some(p) = &c.password {
        o = o.password(p);
    } else if c.url.as_deref().is_none_or(|u| db_conn::url_passwords(u).is_empty()) {
        // sqlx has already filled one from `~/.pgpass`, looked up with its default host, not this
        // one; an empty password replaces it (and is what sqlx sends when it has none).
        o = o.password("");
    }
    if let Some(m) = c.ssl.mode {
        o = o.ssl_mode(match m {
            SslMode::Disable => PgSslMode::Disable,
            SslMode::Prefer => PgSslMode::Prefer,
            SslMode::Require => PgSslMode::Require,
            SslMode::VerifyCa => PgSslMode::VerifyCa,
            SslMode::VerifyFull => PgSslMode::VerifyFull,
        });
    }
    if let Some(p) = &c.ssl.ca {
        o = o.ssl_root_cert(p);
    }
    if let Some(p) = &c.ssl.cert {
        o = o.ssl_client_cert(p);
    }
    if let Some(p) = &c.ssl.key {
        o = o.ssl_client_key(p);
    }
    // Postgres never uses TLS on a local socket (libpq ignores `sslmode` there), but sqlx would try it.
    if o.get_socket().is_some() || o.get_host().starts_with('/') {
        o = o.ssl_mode(PgSslMode::Disable);
    }
    Ok(o.application_name(&unique_app_name()).disable_statement_logging())
}

/// `siesta-<pid>-<time>-<n>`: unique per connection, so a cancel can tell its backend apart ([`Target`]).
fn unique_app_name() -> String {
    static N: AtomicU64 = AtomicU64::new(0);
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
    format!("siesta-{}-{t:x}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed))
}

fn mysql_options(c: &Connection) -> Result<MySqlConnectOptions, DbError> {
    let mut o = match &c.url {
        Some(u) => u.parse::<MySqlConnectOptions>().map_err(|e| DbError::msg(format!("invalid url: {e}")))?,
        None => MySqlConnectOptions::new(),
    };
    if let Some(file) = socket_path(c)? {
        o = o.socket(file);
    } else if let Some(h) = &c.host {
        o = o.host(h);
    } else if c.ssh.is_some() && c.url.is_none() {
        o = o.host("localhost");
    }
    if let Some(p) = c.port {
        o = o.port(p);
    }
    if let Some(d) = &c.database {
        o = o.database(d);
    }
    if let Some(u) = &c.user {
        o = o.username(u);
    }
    if let Some(p) = &c.password {
        o = o.password(p);
    }
    if let Some(m) = c.ssl.mode {
        o = o.ssl_mode(match m {
            SslMode::Disable => MySqlSslMode::Disabled,
            SslMode::Prefer => MySqlSslMode::Preferred,
            SslMode::Require => MySqlSslMode::Required,
            SslMode::VerifyCa => MySqlSslMode::VerifyCa,
            SslMode::VerifyFull => MySqlSslMode::VerifyIdentity,
        });
    }
    if let Some(p) = &c.ssl.ca {
        o = o.ssl_ca(p);
    }
    if let Some(p) = &c.ssl.cert {
        o = o.ssl_client_cert(p);
    }
    if let Some(p) = &c.ssl.key {
        o = o.ssl_client_key(p);
    }
    // MySQL does not use TLS on a local socket either.
    if o.get_socket().is_some() || o.get_host().starts_with('/') {
        o = o.ssl_mode(MySqlSslMode::Disabled);
    }
    Ok(o.disable_statement_logging())
}

pub fn dialect(d: Driver) -> Dialect {
    match d {
        Driver::Postgres => Dialect::Postgres,
        Driver::MySql => Dialect::MySql,
        Driver::Elastic => Dialect::Elastic,
        Driver::Mongo => Dialect::Mongo,
        Driver::Sqlite => Dialect::Sqlite,
    }
}

type SqlxResult<T> = Result<T, sqlx::Error>;

fn sql_str(s: &str) -> sqlx::SqlStr {
    AssertSqlSafe(s.to_string()).into_sql_str()
}

/// The databases `c`'s credentials can open. Postgres connects to a database even to list them, and
/// the default one (the user's name) often doesn't exist: on SQLSTATE `3D000` it retries on
/// `postgres`, then `template1`.
pub async fn list_databases(c: &Connection, connect_timeout: Duration) -> Result<Vec<String>, DbError> {
    if matches!(c.driver, Driver::Elastic | Driver::Sqlite) {
        // A cluster or a file has no databases to pick; `@database` does not apply.
        return Ok(Vec::new());
    }
    let mut tried: Vec<Option<String>> = vec![c.database.clone().filter(|d| !d.is_empty())];
    let mut conn = c.clone();
    conn.database = tried[0].clone();
    loop {
        match Session::open_with(&conn, connect_timeout).await {
            Ok(mut s) => {
                let names = s.databases().await;
                s.close().await;
                return names;
            }
            Err(e) if c.driver == Driver::Postgres && e.code.as_deref() == Some("3D000") => {
                let Some(next) = ["postgres", "template1"].into_iter().find(|n| !tried.iter().any(|t| t.as_deref() == Some(*n))) else { return Err(e) };
                tried.push(Some(next.into()));
                conn.database = Some(next.into());
            }
            Err(e) => return Err(e),
        }
    }
}

impl Session {
    /// Connects and applies `schema`, `read_only` and `init_sql`.
    pub async fn open(c: &Connection) -> Result<Session, DbError> {
        Self::open_with(c, CONNECT_TIMEOUT).await
    }

    /// [`open`](Self::open) with a connect timeout over the whole attempt (TLS, handshake, setup
    /// statements); also used by cancel and reconnect of this session.
    pub async fn open_with(c: &Connection, connect_timeout: Duration) -> Result<Session, DbError> {
        // The one place the password is decrypted (also on reconnect: `spec` keeps the resolved copy).
        let resolved = c.resolve_password().map_err(DbError::msg)?;
        let c = &resolved;
        let e = |error: sqlx::Error| {
            // A missing database during a query (e.g. SHOW TABLES FROM ...) is a
            // SQL error on a healthy session. Classify server codes only on open.
            let mysql = error.as_database_error()
                .and_then(|d| d.try_downcast_ref::<sqlx::mysql::MySqlDatabaseError>())
                .map(|d| d.number());
            let mut e = DbError::from_sqlx(error, 0, 0);
            if let Some(code) = &e.code {
                e.connect_reason = ConnectReason::database(code, mysql);
            }
            // SQLSTATE class 28: invalid authorization (Postgres 28P01 / 28000, MySQL 28000).
            if c.driver.has_server() && !c.has_password() && e.code.as_deref().is_some_and(|code| code.starts_with("28")) {
                // In the message, not the hint: connect errors are shown as plain text everywhere.
                e.message = format!("{}. No password is stored for `{1}`: set it in the connection form or with `siesta connections set-password {1}`", e.message, c.name);
            }
            // rustls has no DHE / RSA key exchange, and MySQL 5.7 on OpenSSL 1.0 offers nothing else.
            // Never a silent fallback to plain text: the user decides.
            if c.driver == Driver::MySql && e.message.contains("HandshakeFailure") {
                e.message = format!("{}. The server refused the TLS handshake: it has no cipher in common with Siesta (MySQL 5.7 and older lack ECDHE). Set the SSL mode to `disable` (`ssl.mode`) to connect without encryption, through an SSH tunnel if the network is not trusted", e.message);
            }
            e
        };
        let dest = c.ssh.as_deref().map(|s| db_conn::ssh_destination(s).map_err(|e| DbError::msg(format!("invalid ssh `{s}`: {e}")))).transpose()?;
        if dest.is_some() && c.socket.is_some() {
            return Err(DbError::msg(NO_SOCKET_WITH_SSH));
        }
        let opts = match c.driver {
            Driver::Postgres => Opts::Pg(pg_options(c)?),
            Driver::MySql => Opts::My(mysql_options(c)?),
            Driver::Elastic => Opts::Es(es::base_url(c)?, Arc::default()),
            Driver::Mongo => Opts::Mongo(mongo::target(c), Arc::default()),
            Driver::Sqlite => Opts::Lite(lite::options(c)?, Arc::default()),
        };
        // The server as the SSH server sees it; refusals come before any `ssh` starts.
        let route = match dest {
            Some(d) => {
                let (host, port) = opts.remote(c).await?;
                let remote = if host.contains(':') { format!("[{host}]:{port}") } else { format!("{host}:{port}") };
                let via = Via { dest: d.destination(), remote };
                Some((d, host, port, via))
            }
            None => None,
        };
        let named = route.as_ref().map(|r| format!("{} via SSH {}", r.3.remote, r.3.dest)).or_else(|| opts.target());
        // sqlx 0.9 has no connect timeout on the connect options: this one is the guarantee, for the tunnel too.
        within(named, connect_timeout, async {
            let mut tunnel = None;
            let mut via = None;
            if let Some((d, host, port, v)) = &route {
                // A little under the whole budget: the tunnel's own message wins over the generic one.
                tunnel = Some(tunnel::open(d, host, *port, connect_timeout.mul_f32(0.9)).await?);
                via = Some(v.clone());
            }
            let local = tunnel.as_ref().map(|t| t.local_port());
            let live = Arc::new(Live { opts: opts.through(local), _tunnel: tunnel, via });
            let conn = match &live.opts {
                Opts::Pg(o) => Conn::Pg(PgConnection::connect_with(o).await.map_err(e)?),
                Opts::My(o) => Conn::My(MySqlConnection::connect_with(o).await.map_err(e)?),
                Opts::Es(_, abort) => {
                    let mut es = es::Es::open(c, local).await?;
                    es.abort = abort.clone();
                    Conn::Es(es)
                }
                Opts::Mongo(_, abort) => {
                    let mut m = mongo::Mongo::open(c, local).await?;
                    m.abort = abort.clone();
                    Conn::Mongo(m)
                }
                Opts::Lite(o, stop) => {
                    let mut conn = SqliteConnection::connect_with(o).await.map_err(e)?;
                    lite::watch(&mut conn, stop.clone()).await.map_err(e)?;
                    Conn::Lite(conn)
                }
            };
            let mut s = Session {
                conn,
                opts: Arc::new(Mutex::new(live)),
                spec: c.clone(),
                target: Arc::default(),
                in_tx: false,
                autocommit_off: false,
                mariadb: false,
                timeout_ms: None,
                timeout_applied: None,
                lock_timeout: false,
                agent: false,
                manual_commit: false,
                pg_types: HashMap::new(),
                connect_timeout,
                max_rows: MAX_ROWS,
            };
            s.init_defaults().await.map_err(e)?;
            if s.dialect().is_sql() && let Some(init) = &c.init_sql {
                for st in sql_split::split(init, s.dialect()).statements {
                    s.simple(st.text(init)).await.map_err(|err| DbError { connect_reason: Some(ConnectReason::InitSql), ..e(err) })?;
                }
            }
            // After `init_sql`: it may set `application_name`.
            s.read_target().await.map_err(e)?;
            Ok(s)
        })
        .await
    }

    /// The statement timeout of this session (`None` = none), applied now and again after a
    /// reconnect: Postgres `statement_timeout`, MySQL `max_execution_time` (SELECT only),
    /// MariaDB `max_statement_time`.
    pub async fn set_statement_timeout(&mut self, ms: Option<u64>) -> Result<(), DbError> {
        self.timeout_ms = ms;
        self.apply_timeout().await.map_err(|e| DbError::from_sqlx(e, 0, 0))
    }

    /// For an agent, after `init_sql` (which is the user's and may `ATTACH`): from now on SQLite
    /// itself refuses `ATTACH` and `VACUUM INTO`, so the connection reaches no file but its own.
    /// On MySQL each agent read on a read-only session gets a separate read-only transaction.
    pub async fn restrict_agent(&mut self) -> Result<(), DbError> {
        if let Conn::Lite(c) = &mut self.conn {
            lite::deny_attach(c).await?;
        }
        if self.spec.read_only && let Conn::My(c) = &mut self.conn {
            // Never let START TRANSACTION implicitly commit pending setup work.
            c.execute("ROLLBACK").await.map_err(|e| DbError::from_sqlx(e, 0, 0))?;
        }
        self.agent = true;
        Ok(())
    }

    /// Before every statement of a `read_only` session: the read-only state again, since a statement the text checks let through can lift it
    /// (`SET U&"…"`, `set_config('default_transaction_' || 'read_only', …)`); and the server must
    /// read string literals as the checks' lexer does, or `'x\'' …; DELETE …` hides a statement
    /// (Postgres `standard_conforming_strings = off`, MySQL `NO_BACKSLASH_ESCAPES` / `ANSI_QUOTES`;
    /// a client encoding like SJIS / GBK takes the `\` of `丁\'` as part of a character). The
    /// client encoding goes back to UTF-8, which is what siesta sends anyway.
    /// Skipped for `COMMIT` / `ROLLBACK`: a failed Postgres transaction accepts nothing else, and
    /// the next statement's guard undoes whatever that transaction set.
    async fn guard(&mut self, sql: &str) -> Result<(), DbError> {
        if !self.spec.read_only {
            // A mutable agent session can switch databases with USE. MySQL
            // remembers the database at prepare time, while sqlx keys both
            // execution and column metadata only by SQL. Isolate each job.
            if self.agent && let Conn::My(c) = &mut self.conn {
                c.clear_cached_statements().await.map_err(|e| DbError::from_sqlx(e, 0, 0))?;
            }
            return Ok(());
        }
        let file = sql_split::split(sql, self.dialect());
        let text = file.statements.first().map_or("", |s| s.text(sql));
        let first = text.split(|c: char| !c.is_ascii_alphabetic()).next().unwrap_or("");
        // Only a bare one (`ROLLBACK TO SAVEPOINT s`): no literal or comment that a skipped guard
        // would let the server read differently from the checks.
        let bare = text.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c.is_ascii_whitespace());
        if bare && ["commit", "rollback", "end", "abort"].iter().any(|w| first.eq_ignore_ascii_case(w)) {
            return Ok(());
        }
        let mode = "READ ONLY";
        // Locked timeout: the same round trip puts the wanted value back, whatever a statement set.
        // In an aborted Postgres transaction the whole batch fails (25P02), as the statement would.
        let timeout = if self.lock_timeout { self.timeout_sql().map(|t| format!("; {t}")).unwrap_or_default() } else { String::new() };
        let e =|e| DbError::from_sqlx(e, 0, 0);
        match &mut self.conn {
            Conn::Pg(c) => {
                let set = format!("SET SESSION CHARACTERISTICS AS TRANSACTION {mode}; SET standard_conforming_strings = on; SET client_encoding = 'UTF8'{timeout}");
                sqlx::raw_sql(AssertSqlSafe(set)).execute(&mut *c).await.map_err(e)?;
            }
            Conn::My(c) => {
                sqlx::raw_sql(AssertSqlSafe(format!("SET SESSION TRANSACTION {mode}; SET character_set_client = utf8mb4{timeout}"))).execute(&mut *c).await.map_err(e)?;
                let m: String = sqlx::query_scalar("SELECT @@SESSION.sql_mode").fetch_one(&mut *c).await.map_err(e)?;
                if let Some(flag) = mysql_ambiguous(sql, &m) {
                    return Err(DbError { message: format!("Refused: sql_mode {flag} reads this statement's quotes differently from siesta's checks; run it without `\\` / `\"` in literals or without {flag}"), refused: true, ..Default::default() });
                }
            }
            // The file is open read-only: SQLite refuses every write itself.
            Conn::Es(_) | Conn::Mongo(_) | Conn::Lite(_) => {}
        }
        Ok(())
    }

    /// The statement that sets the wanted timeout on the server (SQL connections only).
    fn timeout_sql(&self) -> Option<String> {
        let ms = self.timeout_ms.unwrap_or(0);
        match (&self.conn, self.mariadb) {
            (Conn::Pg(_), _) => Some(format!("SET statement_timeout = {ms}")),
            (Conn::My(_), false) => Some(format!("SET SESSION max_execution_time = {ms}")),
            // Seconds, fractions allowed.
            (Conn::My(_), true) => Some(format!("SET SESSION max_statement_time = {}", ms as f64 / 1000.0)),
            (Conn::Es(_) | Conn::Mongo(_) | Conn::Lite(_), _) => None,
        }
    }

    async fn apply_timeout(&mut self) -> SqlxResult<()> {
        if self.timeout_applied == self.timeout_ms {
            return Ok(());
        }
        let ms = self.timeout_ms.unwrap_or(0);
        match &mut self.conn {
            // The whole HTTP request.
            Conn::Es(es) => es.timeout = (ms > 0).then(|| Duration::from_millis(ms)),
            // The command on the client, and `maxTimeMS` for reads.
            Conn::Mongo(m) => m.timeout = (ms > 0).then(|| Duration::from_millis(ms)),
            // The progress handler's deadline, set per statement (`lite_stop`).
            Conn::Lite(_) => {}
            Conn::Pg(_) | Conn::My(_) => {
                let sql = self.timeout_sql().unwrap_or_default();
                self.simple(&sql).await?;
            }
        }
        self.timeout_applied = self.timeout_ms;
        Ok(())
    }

    async fn init_defaults(&mut self) -> SqlxResult<()> {
        match &mut self.conn {
            Conn::Pg(c) => {
                if let Some(s) = &self.spec.schema {
                    sqlx::query("SELECT set_config('search_path', $1, false)").bind(s).execute(&mut *c).await?;
                }
                if self.spec.read_only {
                    sqlx::raw_sql("SET default_transaction_read_only = on").execute(&mut *c).await?;
                }
            }
            Conn::My(c) => {
                let version = sqlx::query("SELECT VERSION()").fetch_one(&mut *c).await?.try_get::<String, _>(0)?;
                self.mariadb = version.to_ascii_lowercase().contains("mariadb");
                if self.spec.read_only {
                    sqlx::raw_sql("SET SESSION TRANSACTION READ ONLY").execute(&mut *c).await?;
                }
            }
            Conn::Lite(c) => {
                if self.spec.read_only {
                    // Besides the read-only file: temp tables and `ATTACH`ed files can't be written either.
                    sqlx::raw_sql("PRAGMA query_only = ON").execute(&mut *c).await?;
                }
            }
            // No session state on the server: `read_only` is the client check, `init_sql` is SQL.
            Conn::Es(_) | Conn::Mongo(_) => return Ok(()),
        }
        Ok(())
    }

    /// Reads this connection's [`Target`] (shared with the cancel handles).
    async fn read_target(&mut self) -> SqlxResult<()> {
        let t = match &mut self.conn {
            Conn::Pg(c) => {
                let r = sqlx::query("SELECT pg_backend_pid(), current_setting('application_name')").fetch_one(&mut *c).await?;
                Target { id: r.try_get::<i32, _>(0)? as u64, tag: r.try_get(1)? }
            }
            Conn::My(c) => {
                let id: u64 = sqlx::query_scalar("SELECT CONNECTION_ID()").fetch_one(&mut *c).await?;
                Target { id, tag: sqlx::query_scalar(MY_TAG).bind(id).fetch_one(&mut *c).await? }
            }
            Conn::Es(_) | Conn::Mongo(_) | Conn::Lite(_) => Target::default(),
        };
        *self.target.lock().unwrap() = t;
        Ok(())
    }

    async fn simple(&mut self, sql: &str) -> SqlxResult<()> {
        let q = sqlx::raw_sql(AssertSqlSafe(sql.to_string()));
        match &mut self.conn {
            Conn::Pg(c) => q.execute(c).await.map(drop)?,
            Conn::My(c) => q.execute(c).await.map(drop)?,
            Conn::Lite(c) => q.execute(c).await.map(drop)?,
            Conn::Es(_) | Conn::Mongo(_) => return Ok(()),
        }
        if let Some(on) = autocommit_setting(sql, self.dialect()) {
            self.autocommit_off = !on;
        }
        Ok(())
    }

    pub fn dialect(&self) -> Dialect {
        dialect(self.spec.driver)
    }

    /// `pg_backend_pid()` / `CONNECTION_ID()` of the current connection.
    pub fn backend_id(&self) -> u64 {
        self.target.lock().unwrap().id
    }

    /// An open transaction, tracked from the executed `BEGIN` / `COMMIT` / `ROLLBACK`
    /// statements (sqlx does not expose the server's transaction state). MySQL with
    /// `autocommit = 0` is always in one.
    pub fn in_transaction(&self) -> bool {
        self.in_tx || self.autocommit_off
    }

    pub fn cancel_handle(&self) -> CancelHandle {
        CancelHandle { opts: self.opts.clone(), target: self.target.clone(), connect_timeout: self.connect_timeout }
    }

    /// Replaces a dead connection with a new one: same settings, same cancel handles.
    async fn reopen(&mut self) -> Result<(), DbError> {
        let shared = self.target.clone();
        let cell = self.opts.clone();
        *shared.lock().unwrap() = Target::default(); // a cancel must not hit a reused id
        let mut new = Session::open_with(&self.spec.clone(), self.connect_timeout).await?;
        new.max_rows = self.max_rows;
        new.lock_timeout = self.lock_timeout;
        if self.agent {
            new.restrict_agent().await?;
        }
        new.manual_commit = self.manual_commit;
        new.timeout_ms = self.timeout_ms;
        new.apply_timeout().await.map_err(|e| DbError::from_sqlx(e, 0, 0))?;
        *shared.lock().unwrap() = new.target.lock().unwrap().clone();
        new.target = shared;
        // The handles follow to the new options (and tunnel): the old local port may be dead.
        *cell.lock().unwrap() = new.opts.lock().unwrap().clone();
        new.opts = cell;
        *self = new;
        Ok(())
    }

    pub async fn close(self) {
        match self.conn {
            Conn::Pg(c) => drop(c.close().await),
            Conn::My(c) => drop(c.close().await),
            Conn::Lite(c) => drop(c.close().await),
            Conn::Es(_) | Conn::Mongo(_) => {}
        }
    }

    /// Runs one statement (or, for unwrapped kinds, a script). If the connection turned out to be
    /// dead it is reopened once and the statement rerun, with a notice that session state was lost.
    pub async fn run(&mut self, sql: &str, kind: Kind, page: &Page) -> Result<Outcome, DbError> {
        self.run_with_args(sql, kind, page, &[]).await
    }

    // Reject mismatches before sqlx starts waiting for an EXECUTE response.
    // Direct Session callers can supply markers, unlike the CLI template.
    fn check_args(&self, sql: &str, kind: Kind, args: &[String]) -> Result<(), DbError> {
        if !args.is_empty() && (self.dialect() != Dialect::MySql || kind == Kind::Other) {
            return Err(DbError::msg("Positional arguments require a MySQL read"));
        }
        if self.dialect() == Dialect::MySql && (!args.is_empty() || (self.agent && self.spec.read_only))
            && sql_split::mysql_marker_count(sql) != args.len()
        {
            return Err(DbError::msg("MySQL parameter count does not match the supplied values"));
        }
        Ok(())
    }

    /// As [`Session::run`], with positional values for a MySQL read.
    pub async fn run_with_args(&mut self, sql: &str, kind: Kind, page: &Page, args: &[String]) -> Result<Outcome, DbError> {
        self.check_args(sql, kind, args)?;
        if self.lock_timeout {
            timeout_change_check(sql, self.dialect())?;
        }
        if self.spec.read_only {
            read_only_check(sql, self.dialect())?;
        }
        let mut notes: Vec<String> = vec![];
        let mut opened = false;
        if self.manual_commit && kind == Kind::Other {
            match tx_need(sql, self.dialect()) {
                TxNeed::Outside if self.in_tx => {
                    let why = if self.dialect() == Dialect::MySql { "MySQL / MariaDB would commit the open transaction with this statement" } else { "This statement can't run inside the open transaction" };
                    return Err(DbError { message: format!("{why}: commit or roll it back first, then run it again."), refused: true, ..Default::default() });
                }
                TxNeed::Outside => notes.push("Manual commit does not cover this statement: it took effect at once and can't be rolled back.".into()),
                TxNeed::Any => {}
                TxNeed::Opens => {
                    if !self.in_transaction() {
                        if self.begin().await? {
                            notes.push("Connection was lost and reopened; session state (variables, temporary tables) was reset.".into());
                        }
                        opened = true;
                    }
                }
            }
        }
        // Postgres answers COMMIT of a failed transaction with a rollback, and no error.
        let first = strip(sql).split(|c: char| !c.is_ascii_alphabetic()).next().unwrap_or("").to_ascii_uppercase();
        let commits = matches!(first.as_str(), "COMMIT" | "END") && !tx_state(true, sql, self.dialect());
        let failed = self.in_tx && commits && self.transaction_failed().await;
        if failed {
            notes.push("An earlier statement had failed, so Postgres rolled the transaction back: nothing was saved.".into());
        }
        match self.run_once(sql, kind, page, args).await {
            Ok(mut o) => {
                o.notices.splice(0..0, notes);
                // The Postgres tag is `application_name`: follow a statement that may change it.
                self.follow_tag(sql).await;
                Ok(o)
            }
            Err(mut e) if opened && !e.connection_lost => {
                // Nothing else is in it yet: an open (in Postgres also failed) transaction would
                // only be in the way.
                let _ = self.simple("ROLLBACK").await;
                self.in_tx = false;
                // Postgres: not allowed in a transaction block; a procedure that ends transactions.
                if matches!(e.code.as_deref(), Some("25001" | "2D000")) {
                    e.hint = Some("Manual commit opened a transaction for this statement. Turn Manual commit off for the connection to run it.".into());
                }
                Err(e)
            }
            Err(e) if e.connection_lost => {
                self.reopen().await.map_err(DbError::reconnect_failed)?;
                if kind == Kind::Other {
                    // The statement may have run before the connection died: never rerun it blindly.
                    return Err(DbError {
                        message: "Connection was lost and reopened; session state is lost. The statement may or may not have run — check and run it again.".into(),
                        connection_lost: true,
                        ..Default::default()
                    });
                }
                let mut out = self.run_once(sql, kind, page, args).await?;
                out.notices.insert(0, "Connection was lost and reopened; session state (variables, temporary tables, open transaction) was reset.".into());
                Ok(out)
            }
            Err(e) => {
                // A COMMIT that fails in Postgres (a deferred constraint) has ended the transaction.
                if self.dialect() == Dialect::Postgres {
                    self.in_tx = self.in_tx && tx_state(true, sql, Dialect::Postgres);
                }
                self.follow_tag(sql).await;
                Err(e)
            }
        }
    }

    /// Reads the cancel tag again after a statement that may change it (Postgres `application_name`).
    /// A failed read (aborted transaction) keeps the old tag: cancel then refuses, never misfires.
    async fn follow_tag(&mut self, sql: &str) {
        let lower = sql.to_ascii_lowercase();
        if self.dialect() == Dialect::Postgres && ["application_name", "reset", "discard"].iter().any(|w| lower.contains(w)) {
            let _ = self.read_target().await;
        }
    }

    /// Opens the manual-commit transaction. A connection that died while idle is reopened: nothing
    /// has run yet, so trying again is safe. `true`: it was reopened.
    async fn begin(&mut self) -> Result<bool, DbError> {
        let first = self.simple("BEGIN").await.map_err(|e| DbError::from_sqlx(e, 0, 0));
        let reopened = match first {
            Ok(()) => false,
            Err(e) if e.connection_lost => {
                self.reopen().await.map_err(DbError::reconnect_failed)?;
                self.simple("BEGIN").await.map_err(|e| DbError::from_sqlx(e, 0, 0))?;
                true
            }
            Err(e) => return Err(e),
        };
        self.in_tx = true;
        Ok(reopened)
    }

    /// Postgres: a statement failed in the open transaction, which can now only be rolled back.
    async fn transaction_failed(&mut self) -> bool {
        self.dialect() == Dialect::Postgres && self.simple("SELECT 1").await.is_err_and(|e| DbError::from_sqlx(e, 0, 0).code.as_deref() == Some("25P02"))
    }

    /// Commit / Rollback of the open transaction. A failed Postgres transaction is not "committed"
    /// into a silent rollback: it stays open and the error says so.
    pub async fn end_transaction(&mut self, commit: bool) -> Result<(), DbError> {
        if commit && self.transaction_failed().await {
            return Err(DbError::msg("An earlier statement of the transaction failed, so Postgres can't commit it. Roll it back."));
        }
        self.run(if commit { "COMMIT" } else { "ROLLBACK" }, Kind::Other, &Page::default()).await.map(drop)
    }

    /// Every row of a read (`Kind::Query` / `Kind::Read`) into `w`, one at a time, with the
    /// page's sort and filters (its offset and size don't apply). `progress` counts the rows.
    /// Cancel with [`CancelHandle`]. Never retried on a lost connection: rows are already out.
    /// The caller calls `w.finish()` on success.
    pub async fn export<W: std::io::Write>(&mut self, sql: &str, kind: Kind, page: &Page, w: &mut Writer<W>, progress: &AtomicU64) -> Result<(), ExportError> {
        self.export_with_args(sql, kind, page, &[], w, progress).await
    }

    /// As [`Session::export`], with positional values for a MySQL read.
    pub async fn export_with_args<W: std::io::Write>(&mut self, sql: &str, kind: Kind, page: &Page, args: &[String], w: &mut Writer<W>, progress: &AtomicU64) -> Result<(), ExportError> {
        self.check_args(sql, kind, args)?;
        if kind == Kind::Other {
            return Err(DbError::msg("Only reads can be exported: this statement would run again").into());
        }
        if self.lock_timeout {
            timeout_change_check(sql, self.dialect())?;
        }
        if self.spec.read_only {
            read_only_check(sql, self.dialect())?;
        }
        let r = match &self.conn {
            Conn::Es(es) => es.export(sql, kind, page, w, progress).await,
            Conn::Mongo(m) => m.export(sql, kind, page, w, progress, &self.spec).await,
            Conn::Pg(_) | Conn::My(_) | Conn::Lite(_) => self.export_sql(sql, page, args, w, progress).await,
        };
        r.map_err(|e| match e {
            ExportError::Db(mut e) if timed_out(&e) => {
                e.message = format!("{} (stopped after {} rows: raise `run.statement_timeout_ms` / `run.protected_statement_timeout_ms` or narrow the query)", e.message, progress.load(Ordering::Relaxed));
                ExportError::Db(e)
            }
            e => e,
        })
    }

    async fn export_sql<W: std::io::Write>(&mut self, sql: &str, page: &Page, args: &[String], w: &mut Writer<W>, progress: &AtomicU64) -> Result<(), ExportError> {
        self.guard(sql).await?;
        let d = self.dialect();
        let shaped = wrap::has_filters(page) || !page.sort.is_empty();
        // Postgres: always, for the header and the types of an empty or text-cast result.
        let cols = if shaped || d == Dialect::Postgres { self.columns_of(strip(sql)).await? } else { Vec::new() };
        if let Some(c) = wrap::duplicate_column(&cols, d).filter(|_| shaped) {
            return Err(DbError::msg(format!("Cannot export with sort or filters: the column name `{c}` repeats; alias the columns of the statement")).into());
        }
        let mut q = wrap::build_export(sql, d, page, &cols);
        q.params.splice(..0, args.iter().cloned());
        let (prefix, len) = (q.prefix_chars, q.inner_chars);
        let db = move |e| ExportError::Db(DbError::from_sqlx(e, prefix, len));
        let result = match &mut self.conn {
            Conn::Pg(c) => {
                w.columns(&cols)?;
                let mut s = if q.params.is_empty() {
                    sqlx::raw_sql(AssertSqlSafe(q.sql.clone())).fetch_many(&mut *c)
                } else {
                    q.params.iter().fold(sqlx::query(AssertSqlSafe(q.sql.clone())), |s, p| s.bind(p.clone())).fetch(&mut *c).map(|r| r.map(Either::Right)).boxed()
                };
                each_row(&mut s, db, |r: &PgRow| {
                    let row: Vec<Value> = cols.iter().enumerate().map(|(i, c)| pg_cell(r, i).map_or(Value::Null, |s| value::from_pg_text(&c.type_name, &s))).collect();
                    w.row(&row)?;
                    progress.store(w.rows(), Ordering::Relaxed);
                    Ok(())
                })
                .await
            }
            Conn::My(c) => {
                let agent_read = self.agent && self.spec.read_only;
                let mut tx;
                let c = if agent_read {
                    tx = c.begin_with("START TRANSACTION READ ONLY").await.map_err(db)?;
                    &mut *tx
                } else {
                    &mut *c
                };
                let mut s = if q.params.is_empty() && !agent_read {
                    sqlx::raw_sql(AssertSqlSafe(q.sql.clone())).fetch_many(&mut *c)
                } else {
                    q.params.iter().fold(sqlx::query(AssertSqlSafe(q.sql.clone())), |s, p| s.bind(p.clone())).fetch(&mut *c).map(|r| r.map(Either::Right)).boxed()
                };
                let mut header: Option<Vec<Column>> = None;
                each_row(&mut s, db, |r: &MySqlRow| {
                    if header.is_none() {
                        let cols: Vec<Column> = r.columns().iter().map(|c| Column { name: c.name().to_string(), type_name: c.type_info().name().to_string() }).collect();
                        w.columns(&cols)?;
                        header = Some(cols);
                    }
                    let cols = header.as_deref().unwrap_or_default();
                    let row: Vec<Value> = cols.iter().enumerate().map(|(i, c)| my_value(r, i, &c.type_name)).collect();
                    w.row(&row)?;
                    progress.store(w.rows(), Ordering::Relaxed);
                    Ok(())
                })
                .await
            }
            Conn::Lite(c) => {
                let stop = lite_stop(&self.opts);
                stop.arm(self.timeout_ms.filter(|&ms| ms > 0).map(Duration::from_millis));
                let mut s = if q.params.is_empty() {
                    sqlx::raw_sql(AssertSqlSafe(q.sql.clone())).fetch_many(&mut *c)
                } else {
                    q.params.iter().fold(sqlx::query(AssertSqlSafe(q.sql.clone())), |s, p| s.bind(p.clone())).fetch(&mut *c).map(|r| r.map(Either::Right)).boxed()
                };
                let mut header: Option<Vec<Column>> = None;
                let r = each_row(&mut s, db, |r: &SqliteRow| {
                    if header.is_none() {
                        let cols: Vec<Column> = r.columns().iter().map(|c| Column { name: c.name().to_string(), type_name: lite::type_name(c.type_info()) }).collect();
                        w.columns(&cols)?;
                        header = Some(cols);
                    }
                    let cols = header.as_deref().unwrap_or_default();
                    let row: Vec<Value> = cols.iter().enumerate().map(|(i, c)| lite::cell(r, i, &c.type_name)).collect();
                    w.row(&row)?;
                    progress.store(w.rows(), Ordering::Relaxed);
                    Ok(())
                })
                .await;
                drop(s);
                stop.disarm();
                r.map_err(|e| match e {
                    ExportError::Db(e) => ExportError::Db(stop.explain(e)),
                    e => e,
                })
            }
            Conn::Es(_) | Conn::Mongo(_) => Ok(()),
        };
        if let Err(ExportError::Write(_)) = &result {
            // The server is still sending: stop it, so the session's next use needn't drain it all.
            let _ = self.cancel_handle().cancel().await;
        }
        result?;
        // MySQL / SQLite, no rows: the header still names the columns, when the statement can be prepared.
        if matches!(d, Dialect::MySql | Dialect::Sqlite) && w.rows() == 0 {
            let cols = self.columns_of(strip(sql)).await.unwrap_or_default();
            w.columns(&cols)?;
        }
        Ok(())
    }

    /// `SELECT count(*)` over the same statement and filters (no paging).
    pub async fn count(&mut self, sql: &str, filters: &[(String, String)]) -> Result<u64, DbError> {
        if self.spec.read_only && self.dialect() == Dialect::MySql {
            read_only_check(sql, self.dialect())?;
            self.guard(sql).await?;
        }
        if let Conn::Es(es) = &self.conn {
            return es.count(sql, filters).await;
        }
        if let Conn::Mongo(m) = &self.conn {
            return m.count(sql, filters, &self.spec).await;
        }
        let d = self.dialect();
        if sql_split::top_level(strip(sql), d).procedure {
            return Err(DbError::msg("Cannot count: `PROCEDURE ANALYSE` cannot stand in a subquery"));
        }
        let filtered = filters.iter().any(|f| wrap::parse_filter(&f.1).is_some());
        let cols = if filtered || d == Dialect::MySql { self.columns_of(strip(sql)).await? } else { Vec::new() };
        if let Some(c) = wrap::duplicate_column(&cols, d).filter(|_| d == Dialect::MySql || filtered) {
            return Err(DbError::msg(format!("Cannot count: the column name `{c}` repeats; alias the columns of the statement")));
        }
        let w = wrap::build_count(sql, d, filters, &cols);
        let types = (d == Dialect::Postgres).then(|| vec!["int8".to_string()]);
        let raw = self.fetch(&w.sql, &w.params, types.as_deref(), None, 1, false).await;
        let raw = raw.map_err(|e| self.explain(DbError::from_sqlx(e, w.prefix_chars, w.inner_chars)))?;
        match raw.rows.first().and_then(|r| r.first()) {
            Some(Value::Int(n)) => Ok(*n as u64),
            other => Err(DbError::msg(format!("unexpected count result: {other:?}"))),
        }
    }

    async fn run_once(&mut self, sql: &str, kind: Kind, page: &Page, args: &[String]) -> Result<Outcome, DbError> {
        if let Conn::Es(es) = &self.conn {
            return es.run(sql, kind, page, self.max_rows).await;
        }
        if let Conn::Mongo(m) = &self.conn {
            return m.run(sql, kind, page, self.max_rows, &self.spec).await;
        }
        // Here, not in `run`: the retry after a reconnect needs it too.
        self.guard(sql).await?;
        let started = Instant::now();
        let d = self.dialect();
        let mut notices = Vec::new();
        let mut wrapped = kind == Kind::Query;
        let (exec_sql, mut params, prefix, len, known, limit) = if wrapped {
            let appends = wrap::appends(sql, d, page);
            let refused = if appends { None } else { wrap::unwrappable(sql, d) };
            // Columns are needed for filters, and (MySQL) to see repeated names before wrapping.
            let need_cols = refused.is_none() && (wrap::has_filters(page) || !page.sort.is_empty() || (d == Dialect::MySql && !appends));
            let cols = if need_cols { self.columns_of(strip(sql)).await? } else { Vec::new() };
            // `SELECT * FROM a JOIN b` with two `id`s cannot be a derived table (MySQL) and its
            // filters / sort would be ambiguous: run it as it is, like an unwrappable statement.
            let why = refused.map(|r| (r.to_string(), "")).or_else(|| {
                wrap::duplicate_column(&cols, d).map(|dup| (format!("The column name `{dup}` repeats"), " Alias the columns for server-side paging."))
            });
            match why {
                Some((why, fix)) => {
                    wrapped = false;
                    notices.push(format!("{why}, so the statement runs unwrapped: rows are cut at results.max_rows, sorting is local, filters are off.{fix}"));
                    (sql.to_string(), Vec::new(), 0, usize::MAX - 1, None, self.max_rows)
                }
                None => {
                    let w = wrap::build(sql, d, page, &cols);
                    (w.sql, w.params, w.prefix_chars, w.inner_chars, (!cols.is_empty()).then_some(cols), page.size as usize + 1)
                }
            }
        } else {
            (sql.to_string(), Vec::new(), 0, usize::MAX - 1, None, self.max_rows)
        };
        // The inner query's placeholders precede the wrapper's filters.
        params.splice(..0, args.iter().cloned());
        let types: Option<Vec<String>> = (d == Dialect::Postgres && !params.is_empty()).then(|| known.iter().flatten().map(|c| c.type_name.clone()).collect());
        let describe_empty = kind != Kind::Other || sql.to_lowercase().contains("returning");
        let raw = self.fetch(&exec_sql, &params, types.as_deref(), known.as_deref(), limit, describe_empty).await;
        let mut raw = raw.map_err(|e| self.explain(DbError::from_sqlx(e, prefix, len)))?;
        let mut has_more = false;
        if wrapped {
            has_more = raw.rows.len() > page.size as usize;
            raw.rows.truncate(page.size as usize);
            raw.truncated = false;
        }
        if raw.extra_sets > 0 {
            notices.push(format!("{} more result set{} not shown", raw.extra_sets, if raw.extra_sets == 1 { "" } else { "s" }));
        }
        if kind == Kind::Other && d == Dialect::MySql {
            notices.extend(self.mysql_warnings().await);
        }
        // MariaDB reports 0 affected rows for `DELETE … RETURNING`: the returned rows are the count.
        if d == Dialect::MySql && raw.affected == 0 {
            raw.affected = raw.rows.len() as u64;
        }
        self.in_tx = tx_state(self.in_tx, sql, d);
        if let Some(on) = autocommit_setting(sql, d) {
            self.autocommit_off = !on;
        }
        Ok(Outcome {
            columns: raw.columns,
            rows: raw.rows,
            wrapped,
            has_more,
            truncated: raw.truncated,
            rows_affected: (kind == Kind::Other).then_some(raw.affected),
            notices,
            executed_sql: exec_sql,
            params,
            in_transaction: self.in_transaction(),
            raw: None,
            duration: started.elapsed(),
        })
    }

    /// Column names and types of a statement, without running it.
    async fn columns_of(&mut self, inner: &str) -> Result<Vec<Column>, DbError> {
        let len = inner.chars().count();
        let e = |e| DbError::from_sqlx(e, 0, len);
        let sql = sql_str(inner);
        let cols = match &mut self.conn {
            Conn::Pg(c) => c.prepare(sql).await.map_err(e)?.columns().iter().map(|c| (c.name().to_string(), pg_name(c.type_info()), c.type_info().oid().map(|o| o.0))).collect(),
            Conn::My(c) => c.prepare(sql).await.map_err(e)?.columns().iter().map(|c| (c.name().to_string(), c.type_info().name().to_string(), None)).collect(),
            Conn::Lite(c) => c.prepare(sql).await.map_err(e)?.columns().iter().map(|c| (c.name().to_string(), lite::type_name(c.type_info()), None)).collect(),
            Conn::Es(_) | Conn::Mongo(_) => Vec::new(),
        };
        Ok(self.name_columns(cols).await)
    }

    /// Resolves Postgres types sqlx doesn't know by name (enums, extensions) through `pg_type`.
    async fn name_columns(&mut self, cols: Vec<(String, String, Option<u32>)>) -> Vec<Column> {
        let mut out = Vec::new();
        for (name, mut ty, oid) in cols {
            if let (true, Some(oid), Conn::Pg(_)) = (ty == "?", oid, &self.conn) {
                ty = self.pg_type_by_oid(oid).await;
            }
            out.push(Column { name, type_name: ty });
        }
        out
    }

    async fn pg_type_by_oid(&mut self, oid: u32) -> String {
        if let Some(n) = self.pg_types.get(&oid) {
            return n.clone();
        }
        let Conn::Pg(c) = &mut self.conn else { return "?".into() };
        let name = sqlx::query("SELECT typname::text FROM pg_type WHERE oid = $1")
            .bind(Oid(oid))
            .fetch_optional(c)
            .await
            .ok()
            .flatten()
            .and_then(|r| r.try_get::<String, _>(0).ok())
            .map(|n| value::pg_type_name(&n))
            .unwrap_or_else(|| format!("oid:{oid}"));
        self.pg_types.insert(oid, name.clone());
        name
    }

    /// Streams the rows of one statement. `types` (Postgres, text-cast columns) and `known`
    /// override what the rows themselves say.
    async fn fetch(&mut self, sql: &str, params: &[String], types: Option<&[String]>, known: Option<&[Column]>, limit: usize, describe_empty: bool) -> SqlxResult<Raw> {
        match &mut self.conn {
            Conn::Pg(c) => {
                let stream = if params.is_empty() {
                    sqlx::raw_sql(AssertSqlSafe(sql.to_string())).fetch_many(&mut *c)
                } else {
                    // Prepared statements are used for filtered pages only: one statement, rows only.
                    params.iter().fold(sqlx::query(AssertSqlSafe(sql.to_string())), |q, p| q.bind(p.clone())).fetch(&mut *c).map(|r| r.map(Either::Right)).boxed()
                };
                let (rows, affected, truncated, extra_sets) = drain(stream, limit, |q| q.rows_affected()).await?;
                let meta: Vec<(String, String, Option<u32>)> = match (rows.first(), known) {
                    (_, Some(k)) => k.iter().map(|c| (c.name.clone(), c.type_name.clone(), None)).collect(),
                    (Some(r), None) => r.columns().iter().map(|c| (c.name().to_string(), pg_name(c.type_info()), c.type_info().oid().map(|o| o.0))).collect(),
                    (None, None) if describe_empty => match c.prepare(sql_str(sql)).await {
                        Ok(s) => s.columns().iter().map(|c| (c.name().to_string(), pg_name(c.type_info()), c.type_info().oid().map(|o| o.0))).collect(),
                        Err(_) => Vec::new(),
                    },
                    _ => Vec::new(),
                };
                let mut columns = self.name_columns(meta).await;
                if let Some(t) = types {
                    for (c, t) in columns.iter_mut().zip(t) {
                        c.type_name = t.clone();
                    }
                }
                let rows = rows
                    .iter()
                    .map(|r| {
                        columns
                            .iter()
                            .enumerate()
                            .map(|(i, c)| match pg_cell(r, i) {
                                None => Value::Null,
                                Some(s) => value::from_pg_text(&c.type_name, &s),
                            })
                            .collect()
                    })
                    .collect();
                Ok(Raw { columns, rows, affected, truncated, extra_sets })
            }
            Conn::My(c) => {
                // Force the single-statement protocol only for read-only agent calls.
                // MySQL 5.7 needs the text protocol for manual session commands.
                // Dropping the agent transaction schedules ROLLBACK on every exit.
                let agent_read = self.agent && self.spec.read_only;
                let mut tx;
                let c = if agent_read {
                    tx = c.begin_with("START TRANSACTION READ ONLY").await?;
                    &mut *tx
                } else {
                    &mut *c
                };
                let stream = if params.is_empty() && !agent_read {
                    sqlx::raw_sql(AssertSqlSafe(sql.to_string())).fetch_many(&mut *c)
                } else {
                    params.iter().fold(sqlx::query(AssertSqlSafe(sql.to_string())), |q, p| q.bind(p.clone())).fetch(&mut *c).map(|r| r.map(Either::Right)).boxed()
                };
                let (rows, affected, truncated, extra_sets) = drain(stream, limit, |q| q.rows_affected()).await?;
                let columns: Vec<Column> = match rows.first() {
                    Some(r) => r.columns().iter().map(|c| Column { name: c.name().to_string(), type_name: c.type_info().name().to_string() }).collect(),
                    None if describe_empty => match c.prepare(sql_str(sql)).await {
                        Ok(s) => s.columns().iter().map(|c| Column { name: c.name().to_string(), type_name: c.type_info().name().to_string() }).collect(),
                        Err(_) => Vec::new(),
                    },
                    None => Vec::new(),
                };
                let rows = rows.iter().map(|r| columns.iter().enumerate().map(|(i, c)| my_value(r, i, &c.type_name)).collect()).collect();
                Ok(Raw { columns, rows, affected, truncated, extra_sets })
            }
            Conn::Lite(c) => {
                let stop = lite_stop(&self.opts);
                stop.arm(self.timeout_ms.filter(|&ms| ms > 0).map(Duration::from_millis));
                let stream = if params.is_empty() {
                    sqlx::raw_sql(AssertSqlSafe(sql.to_string())).fetch_many(&mut *c)
                } else {
                    params.iter().fold(sqlx::query(AssertSqlSafe(sql.to_string())), |q, p| q.bind(p.clone())).fetch(&mut *c).map(|r| r.map(Either::Right)).boxed()
                };
                let drained = drain(stream, limit, |q| q.rows_affected()).await;
                stop.disarm();
                let (rows, affected, truncated, extra_sets) = drained?;
                let mut columns: Vec<Column> = match rows.first() {
                    Some(r) => r.columns().iter().map(|c| Column { name: c.name().to_string(), type_name: lite::type_name(c.type_info()) }).collect(),
                    None if describe_empty => match c.prepare(sql_str(sql)).await {
                        Ok(s) => s.columns().iter().map(|c| Column { name: c.name().to_string(), type_name: lite::type_name(c.type_info()) }).collect(),
                        Err(_) => Vec::new(),
                    },
                    None => Vec::new(),
                };
                // The wrapper's columns lose the declared type that the statement's own have.
                for (c, k) in columns.iter_mut().zip(known.unwrap_or_default()) {
                    if c.type_name == "NULL" {
                        c.type_name = k.type_name.clone();
                    }
                }
                let rows: Vec<Vec<Value>> = rows.iter().map(|r| columns.iter().enumerate().map(|(i, c)| lite::cell(r, i, &c.type_name)).collect()).collect();
                // An expression has no declared type: name it by what it holds.
                for (i, c) in columns.iter_mut().enumerate() {
                    if c.type_name == "NULL"
                        && let Some(t) = rows.iter().find_map(|r| r.get(i).and_then(lite::held_type))
                    {
                        c.type_name = t.into();
                    }
                }
                Ok(Raw { columns, rows, affected, truncated, extra_sets })
            }
            // `run_once` / `count` answer Elasticsearch and MongoDB before any SQL is built.
            Conn::Es(_) | Conn::Mongo(_) => Ok(Raw { columns: Vec::new(), rows: Vec::new(), affected: 0, truncated: false, extra_sets: 0 }),
        }
    }

    /// A SQLite statement stopped by its progress handler says why (cancel or timeout).
    fn explain(&self, e: DbError) -> DbError {
        match &self.conn {
            Conn::Lite(_) => lite_stop(&self.opts).explain(e),
            _ => e,
        }
    }

    /// `SHOW WARNINGS` right after a statement; best effort.
    async fn mysql_warnings(&mut self) -> Vec<String> {
        let Conn::My(c) = &mut self.conn else { return Vec::new() };
        let Ok(rows) = sqlx::raw_sql("SHOW WARNINGS").fetch_all(c).await else { return Vec::new() };
        rows.iter()
            .map(|r| {
                let t = |i, ty| my_value(r, i, ty).display();
                format!("{} {}: {}", t(0, "VARCHAR"), t(1, "INT"), t(2, "VARCHAR"))
            })
            .collect()
    }
}

struct Raw {
    columns: Vec<Column>,
    rows: Vec<Vec<Value>>,
    affected: u64,
    truncated: bool,
    /// Result sets with rows after the first one (they are dropped).
    extra_sets: usize,
}

/// Collects the rows of the first result set up to `limit`; a further row sets `truncated` and
/// stops reading (sqlx drains the rest of the result before the connection's next use). Rows of
/// later sets (`CALL p()`, several statements in one run) have other columns and are dropped,
/// the sets are counted.
async fn drain<Q, R>(mut s: impl Stream<Item = SqlxResult<Either<Q, R>>> + Unpin, limit: usize, affected: impl Fn(&Q) -> u64) -> SqlxResult<(Vec<R>, u64, bool, usize)> {
    let (mut rows, mut n, mut truncated) = (Vec::new(), 0, false);
    // `Left` closes a result set. `first_closed`: the first set with rows is over.
    let (mut first_closed, mut in_extra, mut extra) = (false, false, 0);
    while let Some(item) = s.next().await {
        match item? {
            Either::Left(q) => {
                n += affected(&q);
                first_closed |= !rows.is_empty();
                in_extra = false;
            }
            Either::Right(_) if first_closed => {
                if !std::mem::replace(&mut in_extra, true) {
                    extra += 1;
                }
            }
            Either::Right(_) if rows.len() >= limit => {
                truncated = true;
                break;
            }
            Either::Right(r) => rows.push(r),
        }
    }
    Ok((rows, n, truncated, extra))
}

/// Calls `row` for every row of the first result set.
async fn each_row<Q, R>(s: &mut (impl Stream<Item = SqlxResult<Either<Q, R>>> + Unpin), db: impl Fn(sqlx::Error) -> ExportError, mut row: impl FnMut(&R) -> Result<(), ExportError>) -> Result<(), ExportError> {
    let (mut seen, mut done) = (false, false);
    while let Some(item) = s.next().await {
        match item.map_err(&db)? {
            Either::Left(_) => done |= seen,
            Either::Right(r) if !done => {
                seen = true;
                row(&r)?;
            }
            Either::Right(_) => {}
        }
    }
    Ok(())
}

/// What the SQLite progress handler of this session checks (a fresh one for other drivers).
fn lite_stop(cell: &LiveCell) -> Arc<lite::Stop> {
    match &cell.lock().unwrap().opts {
        Opts::Lite(_, s) => s.clone(),
        _ => Arc::default(),
    }
}

/// The server (or, for MongoDB, the client) stopped the statement at its timeout.
fn timed_out(e: &DbError) -> bool {
    let m = e.message.to_ascii_lowercase();
    ["statement timeout", "max_statement_time", "maximum statement execution time"].iter().any(|w| m.contains(w)) || e.code.as_deref() == Some("MaxTimeMSExpired")
}

fn pg_name(t: &sqlx::postgres::PgTypeInfo) -> String {
    value::pg_type_name(t.name())
}

/// Postgres cell as server text (simple-query results and `::text` casts are text).
fn pg_cell(row: &PgRow, i: usize) -> Option<String> {
    let v = row.try_get_raw(i).ok()?;
    if v.is_null() {
        return None;
    }
    Some(match v.as_str() {
        Ok(s) => s.to_string(),
        Err(_) => String::from_utf8_lossy(v.as_bytes().unwrap_or_default()).into_owned(),
    })
}

fn my_value(row: &MySqlRow, i: usize, ty: &str) -> Value {
    // sqlx treats the binary zero date (one length byte, 0) as NULL. A real
    // NULL has no bytes at all. Keep the same sentinel in the text protocol.
    if matches!(ty, "DATE" | "DATETIME" | "TIMESTAMP")
        && let Ok(bytes) = row.try_get_unchecked::<&[u8], _>(i)
    {
        if bytes == [0] {
            return Value::DateTime(if ty == "DATE" { "0000-00-00" } else { "0000-00-00 00:00:00" }.into());
        }
        if bytes == b"0000-00-00" || bytes.starts_with(b"0000-00-00 ") {
            return Value::DateTime(String::from_utf8_lossy(bytes).into_owned());
        }
    }
    match row.try_get_raw(i) {
        Ok(v) if v.is_null() => return Value::Null,
        Err(e) => return Value::Other { type_name: ty.into(), text: format!("<{e}>") },
        _ => {}
    }
    // A `_bin` collation (MariaDB `JSON` = LONGTEXT utf8mb4_bin, `VARCHAR … COLLATE utf8mb4_bin`) sets the
    // BINARY flag, so sqlx names the column BLOB / VARBINARY; only the `binary` charset is truly binary.
    let textual = <String as sqlx::Type<sqlx::MySql>>::compatible(row.column(i).type_info());
    let r: SqlxResult<Value> = (|| {
        Ok(match ty {
            "BINARY" | "VARBINARY" | "BLOB" | "TINYBLOB" | "MEDIUMBLOB" | "LONGBLOB" if textual => value::mysql_text(row.try_get_unchecked::<String, _>(i)?),
            "BOOLEAN" => Value::Bool(row.try_get_unchecked::<i64, _>(i)? != 0),
            "TINYINT" | "SMALLINT" | "MEDIUMINT" | "INT" | "BIGINT" => Value::Int(row.try_get_unchecked::<i64, _>(i)?),
            "YEAR" => Value::Int(row.try_get_unchecked::<u16, _>(i)? as i64),
            "TINYINT UNSIGNED" | "SMALLINT UNSIGNED" | "MEDIUMINT UNSIGNED" | "INT UNSIGNED" | "BIGINT UNSIGNED" => {
                let n = row.try_get_unchecked::<u64, _>(i)?;
                i64::try_from(n).map(Value::Int).unwrap_or_else(|_| Value::Decimal(n.to_string()))
            }
            // f32 → shortest text → f64, so 0.1 stays 0.1.
            "FLOAT" => Value::Float(row.try_get_unchecked::<f32, _>(i)?.to_string().parse().unwrap_or(f64::NAN)),
            "DOUBLE" => Value::Float(row.try_get_unchecked::<f64, _>(i)?),
            "DECIMAL" => Value::Decimal(row.try_get_unchecked::<String, _>(i)?),
            "JSON" => Value::Json(row.try_get_unchecked::<serde_json::Value, _>(i)?),
            "CHAR" | "VARCHAR" | "TEXT" | "TINYTEXT" | "MEDIUMTEXT" | "LONGTEXT" => value::mysql_text(row.try_get_unchecked::<String, _>(i)?),
            "ENUM" | "SET" => Value::Text(row.try_get_unchecked::<String, _>(i)?),
            "BINARY" | "VARBINARY" | "BLOB" | "TINYBLOB" | "MEDIUMBLOB" | "LONGBLOB" => Value::Bytes(row.try_get_unchecked::<Vec<u8>, _>(i)?),
            "DATE" => Value::DateTime(row.try_get_unchecked::<chrono::NaiveDate, _>(i)?.to_string()),
            "DATETIME" | "TIMESTAMP" => Value::DateTime(row.try_get_unchecked::<chrono::NaiveDateTime, _>(i)?.to_string()),
            "TIME" => {
                // Can be negative and exceed 24h, so not chrono; sqlx's own Display doesn't pad hours.
                let t = row.try_get_unchecked::<sqlx::mysql::types::MySqlTime, _>(i)?;
                // (`MySqlTime::is_negative` is inverted in sqlx 0.9.0; ask the sign itself.)
                let sign = if t.sign().is_negative() { "-" } else { "" };
                let frac = if t.microseconds() > 0 { format!(".{:06}", t.microseconds()) } else { String::new() };
                Value::DateTime(format!("{sign}{:02}:{:02}:{:02}{frac}", t.hours(), t.minutes(), t.seconds()))
            }
            "BIT" => Value::Int(row.try_get_unchecked::<Vec<u8>, _>(i)?.iter().fold(0i64, |a, b| a << 8 | *b as i64)),
            _ => {
                let b = row.try_get_unchecked::<Vec<u8>, _>(i)?;
                Value::Other { type_name: ty.into(), text: String::from_utf8_lossy(&b).into_owned() }
            }
        })
    })();
    r.unwrap_or_else(|e| Value::Other { type_name: ty.into(), text: format!("<undecodable: {e}>") })
}

/// Transaction state after running `sql`, tracked from the statements themselves.
/// MySQL DDL commits implicitly. The state is unchanged for anything else (and on errors).
pub(crate) fn tx_state(mut in_tx: bool, sql: &str, d: Dialect) -> bool {
    for st in sql_split::split(sql, d).statements {
        let text = st.text(sql).to_uppercase();
        let mut w = text.split(|c: char| !c.is_ascii_alphanumeric()).filter(|w| !w.is_empty());
        let (a, b) = (w.next().unwrap_or(""), w.next().unwrap_or(""));
        match (a, b) {
            ("BEGIN", _) | ("START", "TRANSACTION") => in_tx = true,
            ("COMMIT" | "END", "PREPARED") | ("ROLLBACK", "PREPARED") | ("ROLLBACK", "TO") => {}
            ("COMMIT" | "END" | "ROLLBACK" | "ABORT", _) => in_tx = false,
            ("CREATE" | "DROP", "TEMPORARY") => {}
            ("CREATE" | "ALTER" | "DROP" | "TRUNCATE" | "RENAME", _) if d == Dialect::MySql => in_tx = false,
            _ => {}
        }
    }
    in_tx
}

/// How a statement that is not a read goes with a manual-commit transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TxNeed {
    /// A change: it belongs in one.
    Opens,
    /// Ends or starts transactions itself, or only sets up the session.
    Any,
    /// Can't be in one (Postgres `VACUUM`, `CREATE DATABASE`), or commits it (MySQL DDL).
    Outside,
}

pub(crate) fn tx_need(sql: &str, d: Dialect) -> TxNeed {
    const ANY: &[&str] = &[
        "BEGIN", "START", "COMMIT", "END", "ROLLBACK", "ABORT", "SAVEPOINT", "RELEASE", "SET", "RESET", "USE", "SHOW", "DISCARD", "LISTEN", "UNLISTEN", "DEALLOCATE", "PREPARE",
        "PRAGMA", "ATTACH", "DETACH", "CHECKPOINT",
    ];
    let mut out = TxNeed::Any;
    for st in sql_split::split(sql, d).statements {
        let text = st.text(sql).to_uppercase();
        // The first words only: a later one may be a string or a name.
        let w: Vec<&str> = text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).filter(|w| !w.is_empty()).take(4).collect();
        let first = w.first().copied().unwrap_or("");
        let second = w.get(1).copied().unwrap_or("");
        let outside = match d {
            Dialect::Postgres => {
                first == "VACUUM"
                    || (matches!(first, "CREATE" | "DROP") && matches!(second, "DATABASE" | "TABLESPACE" | "SUBSCRIPTION"))
                    || (first == "ALTER" && second == "SYSTEM")
                    || (matches!(first, "CREATE" | "DROP" | "REINDEX") && w.contains(&"CONCURRENTLY"))
            }
            Dialect::MySql => {
                (matches!(first, "CREATE" | "DROP") && second != "TEMPORARY") || matches!(first, "ALTER" | "TRUNCATE" | "RENAME" | "GRANT" | "REVOKE" | "ANALYZE" | "OPTIMIZE" | "REPAIR" | "LOCK" | "UNLOCK" | "FLUSH" | "INSTALL" | "UNINSTALL")
            }
            _ => first == "VACUUM",
        };
        if outside {
            return TxNeed::Outside;
        }
        if !ANY.contains(&first) {
            out = TxNeed::Opens;
        }
    }
    out
}

/// `Some(true)` / `Some(false)` when `sql` (MySQL) turns `autocommit` on / off.
pub(crate) fn autocommit_setting(sql: &str, d: Dialect) -> Option<bool> {
    if d != Dialect::MySql {
        return None;
    }
    let mut out = None;
    for st in sql_split::split(sql, d).statements {
        let text = st.text(sql).to_ascii_uppercase();
        let w: Vec<&str> = text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).filter(|w| !w.is_empty()).collect();
        if w.first() != Some(&"SET") {
            continue;
        }
        if let Some(i) = w.iter().position(|x| *x == "AUTOCOMMIT") {
            match w.get(i + 1) {
                Some(&"0" | &"OFF" | &"FALSE") => out = Some(false),
                Some(&"1" | &"ON" | &"TRUE") => out = Some(true),
                _ => {}
            }
        }
    }
    out
}

/// The `read_only` guard: refuses a switch to read-write and everything that writes (by text,
/// see `sql_split::read_only_violation`). Public so a caller can check a whole batch up front.
pub fn read_only_check(sql: &str, d: Dialect) -> Result<(), DbError> {
    let message = if read_write_switch(sql, d) {
        "Read-only connection: the statement switches the session to read-write, which is not allowed. \
         read_only is a safety default, not a security boundary; use a read-only database user for real protection."
            .to_string()
    } else if let Some(m) = sql_split::read_only_violation(sql, d) {
        m
    } else {
        return Ok(());
    };
    Err(DbError { message, refused: true, ..Default::default() })
}

/// Refuses what takes an agent out of its connection, on any connection, before anything runs:
/// - SQLite `ATTACH` and `VACUUM … INTO`, which open or create any file the user can (another
///   connection's `protected` database too); SQLite enforces it ([`Session::restrict_agent`]);
/// - Postgres `COPY` with `PROGRAM` or a server file, which a superuser (the usual local setup)
///   can use to run any command as the server's OS user.
/// - MySQL / MariaDB file operations and executable comments.
// ponytail: text only for `COPY`: a `DO` block or a function can still run one; only a role
// without superuser (`pg_execute_server_program`, `pg_write_server_files`) stops that.
pub fn agent_check(sql: &str, d: Dialect) -> Result<(), DbError> {
    let message = match d {
        Dialect::MySql => match sql_split::mysql_agent_violation(sql) {
            Some(reason) => reason,
            None => return Ok(()),
        },
        Dialect::Sqlite if sql_split::opens_other_file(sql) => "An agent can't open or create other database files (ATTACH, VACUUM INTO); ask the user to run it",
        Dialect::Postgres if sql_split::copies_outside(sql) => "An agent can't run programs or use files on the server (COPY … PROGRAM, COPY with a file name); ask the user to run it, or read with SELECT",
        _ => return Ok(()),
    };
    Err(DbError { message: message.into(), refused: true, ..Default::default() })
}

/// Refuses a statement of an agent on `protected` that changes the statement timeout:
/// `SET [SESSION|LOCAL] statement_timeout`, `RESET statement_timeout` / `RESET ALL` / `DISCARD ALL`,
/// `set_config('statement_timeout', …)`, MySQL `max_execution_time`, MariaDB `max_statement_time`
/// (also `SET STATEMENT … FOR`). The server gets the wanted timeout back before every statement
/// anyway ([`Session::lock_timeout`]); this gives the agent a clear reason.
pub fn timeout_change_check(sql: &str, d: Dialect) -> Result<(), DbError> {
    if !timeout_change(sql, d) {
        return Ok(());
    }
    Err(DbError {
        message: "Protected connection (an agent only reads): changing the statement timeout is not allowed; ask the user to run long statements".into(),
        refused: true,
        ..Default::default()
    })
}

// ponytail: words of the raw text, like `read_write_switch`: a false refusal at worst. A name built
// at run time (`'statement_' || 'timeout'`) is refused for `set_config` by its `||` / `concat` / `format`.
pub(crate) fn timeout_change(sql: &str, d: Dialect) -> bool {
    sql_split::split(sql, d).statements.iter().any(|st| {
        let text = st.text(sql).to_ascii_lowercase();
        let w: Vec<&str> = text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).filter(|w| !w.is_empty()).collect();
        let has = |x: &str| w.contains(&x);
        let var = has("statement_timeout") || has("max_execution_time") || has("max_statement_time");
        match w.first().copied() {
            Some("set") => var,
            Some("reset") => var || has("all"),
            Some("discard") => has("all"),
            Some("select" | "with") => has("set_config") && (var || ["||", "concat", "format(", "chr(", "u&\"", "convert_from", "decode("].iter().any(|x| text.contains(x))),
            _ => false,
        }
    })
}

/// A statement that would lift the session's read-only state (the cheap guard behind
/// `read_only`): `BEGIN` / `START TRANSACTION` / `SET … TRANSACTION` `READ WRITE`,
/// `SET [default_]transaction_read_only`, `SET SESSION CHARACTERISTICS … READ WRITE`,
/// `RESET ALL` / `DISCARD ALL`, `set_config('…transaction_read_only', …)`.
// ponytail: words of the raw text, comments included: `READ /* x */ WRITE` still has both words,
// and a comment saying "read write" is a false refusal, never a miss.
pub(crate) fn read_write_switch(sql: &str, d: Dialect) -> bool {
    sql_split::split(sql, d).statements.iter().any(|st| {
        let text = st.text(sql).to_ascii_lowercase();
        let w: Vec<&str> = text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).filter(|w| !w.is_empty()).collect();
        let has = |x: &str| w.contains(&x);
        let read_write = has("read") && has("write");
        // A name spelled with `U&"…"` escapes (`transaction\005fread\005fonly`) hides from `has`.
        let ro_var = has("transaction_read_only") || has("default_transaction_read_only") || has("tx_read_only") || text.contains("u&\"");
        match w.first().copied() {
            Some("begin" | "start") => read_write,
            Some("set") => read_write || ro_var,
            Some("reset") => has("all") || ro_var,
            Some("discard") => has("all"),
            Some("select" | "with") => has("set_config") && ro_var,
            _ => false,
        }
    })
}

/// The `sql_mode` flag under which MySQL splits `sql` differently from siesta's lexer (backslash
/// escapes in strings, `"` as a string): `NO_BACKSLASH_ESCAPES` with a `\`, `ANSI_QUOTES` with a `"`.
fn mysql_ambiguous(sql: &str, sql_mode: &str) -> Option<&'static str> {
    let on = |f: &str| sql_mode.split(',').any(|m| m.eq_ignore_ascii_case(f));
    if on("NO_BACKSLASH_ESCAPES") && sql.contains('\\') {
        Some("NO_BACKSLASH_ESCAPES")
    } else if on("ANSI_QUOTES") && sql.contains('"') {
        Some("ANSI_QUOTES")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn socket_hosts_and_default_user() {
        let mut c = Connection { name: "t".into(), driver: Driver::Postgres, url: None, host: None, socket: Some(Socket::Path("/tmp".into())), port: None, ssh: None, database: None, user: None, password: None, password_enc: None, ssl: Default::default(), read_only: false, protected: false, schema: None, init_sql: None, color: None, statement_timeout_ms: None, manual_commit: false };
        let o = pg_options(&c).unwrap();
        assert!(!matches!(o.get_username(), "" | "anonymous" | "unknown"));
        assert_eq!(Opts::Pg(o).target(), None);
        c.user = Some("bob".into());
        assert_eq!(pg_options(&c).unwrap().get_username(), "bob");
        c.user = None;
        c.url = Some("postgres://alice@h/d".into());
        assert_eq!(pg_options(&c).unwrap().get_username(), "alice");
        let m = Connection { name: "t".into(), driver: Driver::MySql, url: None, host: None, socket: Some(Socket::Path("/tmp/mysql.sock".into())), port: None, ssh: None, database: None, user: None, password: None, password_enc: None, ssl: Default::default(), read_only: false, protected: false, schema: None, init_sql: None, color: None, statement_timeout_ms: None, manual_commit: false };
        let o = mysql_options(&m).unwrap();
        assert!(o.get_socket().is_some());
        assert_eq!(Opts::My(o).target(), None);
    }

    use super::*;
    use Dialect::{MySql as MY, Postgres as PG};

    fn base(driver: Driver) -> Connection {
        Connection { name: "t".into(), driver, url: None, host: None, socket: None, port: None, ssh: None, database: None, user: None, password: None, password_enc: None, ssl: Default::default(), read_only: false, protected: false, schema: None, init_sql: None, color: None, statement_timeout_ms: None, manual_commit: false }
    }

    #[test]
    fn tunnel_remote_target_pg_and_mysql() {
        let mut c = base(Driver::Postgres);
        c.ssh = Some("bastion".into());
        assert_eq!(pg_remote(&pg_options(&c).unwrap()).unwrap(), ("localhost".into(), 5432));
        c.host = Some("db.internal".into());
        c.port = Some(6543);
        assert_eq!(pg_remote(&pg_options(&c).unwrap()).unwrap(), ("db.internal".into(), 6543));
        c.host = None;
        c.port = None;
        c.url = Some("postgres://u@pg.example.com:7000/d".into());
        assert_eq!(pg_remote(&pg_options(&c).unwrap()).unwrap(), ("pg.example.com".into(), 7000));
        // The fields win over the url.
        c.host = Some("other".into());
        assert_eq!(pg_remote(&pg_options(&c).unwrap()).unwrap(), ("other".into(), 7000));

        let mut m = base(Driver::MySql);
        m.ssh = Some("bastion".into());
        assert_eq!(mysql_remote(&mysql_options(&m).unwrap()).unwrap(), ("localhost".into(), 3306));
        m.url = Some("mysql://u@my.example.com:3307/d".into());
        assert_eq!(mysql_remote(&mysql_options(&m).unwrap()).unwrap(), ("my.example.com".into(), 3307));
        m.port = Some(1);
        assert_eq!(mysql_remote(&mysql_options(&m).unwrap()).unwrap(), ("my.example.com".into(), 1));
    }

    #[test]
    fn tunnel_refuses_name_checking_tls_and_sockets() {
        let mut c = base(Driver::Postgres);
        c.ssh = Some("bastion".into());
        c.ssl.mode = Some(SslMode::VerifyFull);
        assert!(pg_remote(&pg_options(&c).unwrap()).unwrap_err().message.contains("use `verify-ca`"));
        c.ssl.mode = Some(SslMode::VerifyCa);
        assert!(pg_remote(&pg_options(&c).unwrap()).is_ok());
        // From the url too.
        c.ssl.mode = None;
        c.url = Some("postgres://u@h/d?sslmode=verify-full".into());
        assert!(pg_remote(&pg_options(&c).unwrap()).is_err());
        c.url = Some("postgres://u@h/d?host=/var/run/postgresql".into());
        assert!(pg_remote(&pg_options(&c).unwrap()).unwrap_err().message.contains("`socket`"));

        let mut m = base(Driver::MySql);
        m.ssh = Some("bastion".into());
        m.ssl.mode = Some(SslMode::VerifyFull);
        assert!(mysql_remote(&mysql_options(&m).unwrap()).unwrap_err().message.contains("use `verify-ca`"));
        m.ssl.mode = Some(SslMode::VerifyCa);
        assert!(mysql_remote(&mysql_options(&m).unwrap()).is_ok());
    }

    #[test]
    fn unix_socket_ignores_the_ssl_mode() {
        let mut c = base(Driver::Postgres);
        c.socket = Some(Socket::Path("/tmp".into()));
        c.ssl.mode = Some(SslMode::Require);
        assert!(matches!(pg_options(&c).unwrap().get_ssl_mode(), PgSslMode::Disable));
        c.socket = None;
        c.url = Some("postgres://u@h/d?host=/var/run/postgresql&sslmode=require".into());
        assert!(matches!(pg_options(&c).unwrap().get_ssl_mode(), PgSslMode::Disable));
        c.url = None;
        c.host = Some("db".into());
        assert!(matches!(pg_options(&c).unwrap().get_ssl_mode(), PgSslMode::Require));

        let mut m = base(Driver::MySql);
        m.socket = Some(Socket::Path("/tmp/mysql.sock".into()));
        m.ssl.mode = Some(SslMode::Require);
        assert!(matches!(mysql_options(&m).unwrap().get_ssl_mode(), MySqlSslMode::Disabled));
        m.socket = None;
        m.host = Some("db".into());
        assert!(matches!(mysql_options(&m).unwrap().get_ssl_mode(), MySqlSslMode::Required));
    }

    #[tokio::test]
    async fn open_refuses_ssh_combinations_before_connecting() {
        let msg = |c: Connection| async move { Session::open_with(&c, Duration::from_secs(1)).await.err().unwrap().message };
        let mut c = base(Driver::Postgres);
        c.ssh = Some("bastion".into());
        c.socket = Some(Socket::Auto);
        assert!(msg(c.clone()).await.contains("can't be combined"));
        c.socket = None;
        c.ssl.mode = Some(SslMode::VerifyFull);
        assert!(msg(c.clone()).await.contains("verify-ca"));
        c.ssh = Some("-oProxyCommand=x".into());
        assert!(msg(c.clone()).await.contains("invalid ssh"));
        let mut es = base(Driver::Elastic);
        es.ssh = Some("bastion".into());
        es.socket = Some(Socket::Auto);
        assert!(msg(es).await.contains("can't be combined"));
        let mut mongo = base(Driver::Mongo);
        mongo.ssh = Some("bastion".into());
        mongo.url = Some("mongodb+srv://c.example.com/x".into());
        assert!(msg(mongo).await.contains("mongodb+srv"));
    }

    #[test]
    fn tunnel_through_replaces_only_the_server() {
        let mut c = base(Driver::Postgres);
        c.host = Some("db.internal".into());
        c.database = Some("app".into());
        let Opts::Pg(o) = Opts::Pg(pg_options(&c).unwrap()).through(Some(4711)) else { panic!() };
        assert_eq!((o.get_host(), o.get_port(), o.get_database()), ("127.0.0.1", 4711, Some("app")));
        let Opts::My(o) = Opts::My(mysql_options(&base(Driver::MySql)).unwrap()).through(Some(4712)) else { panic!() };
        assert_eq!((o.get_host(), o.get_port()), ("127.0.0.1", 4712));
        let Opts::Pg(o) = Opts::Pg(pg_options(&c).unwrap()).through(None) else { panic!() };
        assert_eq!((o.get_host(), o.get_port()), ("db.internal", 5432));
    }

    #[test]
    fn tunnel_names_the_remote_target() {
        let live = Live { opts: Opts::Es("http://127.0.0.1:4711".into(), Arc::default()), _tunnel: None, via: Some(Via { dest: "deploy@bastion".into(), remote: "es.internal:9200".into() }) };
        assert_eq!(live.target().as_deref(), Some("es.internal:9200 via SSH deploy@bastion"));
        let m = connect_timeout_error(live.target().as_deref(), Duration::from_secs(10)).message;
        assert!(m.starts_with("No response from es.internal:9200 via SSH deploy@bastion within 10 s."));
    }

    /// A one-line HTTP server that answers every request `200 {}`.
    async fn stub_es() -> u16 {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let (mut s, _) = l.accept().await.unwrap();
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let _ = s.read(&mut buf).await;
                    let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}").await;
                });
            }
        });
        port
    }

    #[tokio::test]
    async fn cancel_handle_follows_reopen() {
        let mut c = base(Driver::Elastic);
        c.host = Some("127.0.0.1".into());
        c.port = Some(stub_es().await);
        c.ssl.mode = Some(SslMode::Disable); // The loopback stub speaks plain HTTP.
        let mut s = Session::open_with(&c, Duration::from_secs(5)).await.unwrap();
        let handle = s.cancel_handle();
        let before = handle.opts.lock().unwrap().clone();
        assert!(Arc::ptr_eq(&before, &s.opts.lock().unwrap()));
        s.reopen().await.unwrap();
        let after = handle.opts.lock().unwrap().clone();
        assert!(!Arc::ptr_eq(&before, &after), "the handle still holds the options from before the reopen");
        assert!(Arc::ptr_eq(&after, &s.opts.lock().unwrap()));
        // A handle made before the reopen and one made after share the cell.
        assert!(Arc::ptr_eq(&s.cancel_handle().opts, &handle.opts));
        handle.cancel().await.unwrap();
    }

    #[test]
    fn read_only_guard_refuses_read_write_switches() {
        for (sql, d, want) in [
            ("BEGIN READ WRITE", PG, true),
            ("begin transaction isolation level serializable, read write", PG, true),
            ("START TRANSACTION READ WRITE", MY, true),
            ("SET TRANSACTION READ WRITE", PG, true),
            ("SET SESSION TRANSACTION READ WRITE", MY, true),
            ("SET SESSION CHARACTERISTICS AS TRANSACTION READ WRITE", PG, true),
            ("SET default_transaction_read_only = off", PG, true),
            ("set transaction_read_only to off", PG, true),
            ("SET SESSION transaction_read_only = 0", MY, true),
            ("SET @@session.tx_read_only = 0", MY, true),
            ("RESET ALL", PG, true),
            ("RESET default_transaction_read_only", PG, true),
            ("DISCARD ALL", PG, true),
            ("SELECT set_config('default_transaction_read_only', 'off', false)", PG, true),
            ("SELECT 1; BEGIN READ WRITE; DROP TABLE t", PG, true),
            ("SET SESSION CHARACTERISTICS AS TRANSACTION READ /* x */ WRITE", PG, true),
            ("BEGIN READ -- x\n WRITE", PG, true),
            ("SET SESSION TRANSACTION READ /* x */ WRITE", MY, true),
            (r#"SET U&"default\005ftransaction\005fread\005fonly" = off"#, PG, true),
            (r#"BEGIN; SET u&"transaction\005fread\005fonly" = off"#, PG, true),
            ("BEGIN", PG, false),
            ("BEGIN READ ONLY", PG, false),
            ("START TRANSACTION READ ONLY", MY, false),
            ("SET search_path = a", PG, false),
            ("SET TRANSACTION READ ONLY", PG, false),
            ("RESET search_path", PG, false),
            ("SHOW default_transaction_read_only", PG, false),
            ("SELECT 'read write'", PG, false),
            ("DROP TABLE t", PG, false),
        ] {
            assert_eq!(read_write_switch(sql, d), want, "{sql}");
        }
    }

    #[test]
    fn timeout_change_is_refused_for_agents() {
        for (sql, d, want) in [
            ("SET statement_timeout = 0", PG, true),
            ("set SESSION statement_timeout TO 0", PG, true),
            ("SET LOCAL statement_timeout = '5min'", PG, true),
            ("SET \"Statement_Timeout\" = 0", PG, true),
            ("SET statement_timeout TO DEFAULT", PG, true),
            ("SET statement_timeout = DEFAULT", PG, true),
            ("RESET statement_timeout", PG, true),
            ("RESET ALL", PG, true),
            ("DISCARD ALL", PG, true),
            ("SELECT set_config('statement_timeout', '0', false)", PG, true),
            ("select SET_CONFIG($$Statement_Timeout$$, '0', true)", PG, true),
            ("SELECT set_config(\"statement_timeout\", '0', false)", PG, true),
            ("SELECT set_config('statement_' || 'timeout', '0', false)", PG, true),
            ("WITH x AS (SELECT set_config('statement_timeout', '0', false)) SELECT 1", PG, true),
            ("SELECT 1; SET statement_timeout = 0", PG, true),
            ("SET SESSION max_execution_time = 0", MY, true),
            ("SET max_execution_time=0", MY, true),
            ("SET @@max_execution_time = 0", MY, true),
            ("SET @@SESSION.max_execution_time = 0", MY, true),
            ("SET GLOBAL max_execution_time = 0", MY, true),
            ("SET SESSION max_statement_time = 0", MY, true),
            ("SET @@max_statement_time = 0", MY, true),
            ("SET STATEMENT max_statement_time=0 FOR SELECT SLEEP(100)", MY, true),
            ("SELECT 'statement_timeout'", PG, false),
            ("SHOW statement_timeout", PG, false),
            ("SHOW VARIABLES LIKE 'max_execution_time'", MY, false),
            ("SELECT @@max_execution_time", MY, false),
            ("SET search_path = x", PG, false),
            ("RESET search_path", PG, false),
            ("SET TRANSACTION READ ONLY", PG, false),
            ("SELECT set_config('search_path', 'x', false)", PG, false),
            ("SELECT 1 -- SET statement_timeout = 0", PG, false),
            ("SELECT pg_sleep(1)", PG, false),
        ] {
            assert_eq!(timeout_change(sql, d), want, "{sql}");
        }
    }

    #[test]
    fn what_manual_commit_opens_a_transaction_for() {
        use TxNeed::{Any, Opens, Outside};
        for (sql, pg, my) in [
            ("UPDATE t SET a = 1", Opens, Opens),
            ("SELECT * FROM t FOR UPDATE", Opens, Opens),
            ("WITH a AS (DELETE FROM t RETURNING *) SELECT * FROM a", Opens, Opens),
            ("CALL p()", Opens, Opens),
            ("CREATE TABLE t (a int)", Opens, Outside),
            ("CREATE TEMPORARY TABLE t (a int)", Opens, Opens),
            ("TRUNCATE t", Opens, Outside),
            ("CREATE TABLE c AS SELECT 'x concurrently'", Opens, Outside),
            ("CREATE UNIQUE INDEX CONCURRENTLY i ON t (a)", Outside, Outside),
            ("DROP DATABASE d", Outside, Outside),
            ("VACUUM FULL t", Outside, Opens),
            ("begin", Any, Any),
            ("COMMIT", Any, Any),
            ("SET search_path = a", Any, Any),
        ] {
            assert_eq!((tx_need(sql, PG), tx_need(sql, MY)), (pg, my), "{sql}");
        }
        assert_eq!(tx_need("PRAGMA foreign_keys = ON", Dialect::Sqlite), Any);
        assert_eq!(tx_need("VACUUM", Dialect::Sqlite), Outside);
        assert_eq!(tx_need("DROP TABLE t", Dialect::Sqlite), Opens);
    }

    #[test]
    fn autocommit_is_tracked() {
        for (sql, want) in [
            ("SET autocommit = 0", Some(false)),
            ("set SESSION autocommit=OFF", Some(false)),
            ("SET @@autocommit = 1", Some(true)),
            ("SET @@session.autocommit = 0", Some(false)),
            ("SET autocommit = 0; SET autocommit = 1", Some(true)),
            ("SET names utf8mb4", None),
            ("SELECT 'autocommit'", None),
        ] {
            assert_eq!(autocommit_setting(sql, MY), want, "{sql}");
        }
        assert_eq!(autocommit_setting("SET autocommit = 0", PG), None);
    }

    #[tokio::test]
    async fn only_the_first_result_set_is_kept() {
        use futures_util::stream;
        let items = |v: Vec<Either<u64, i32>>| stream::iter(v.into_iter().map(Ok::<_, sqlx::Error>));
        // rows 1,2 | rows 3 | rows 4,5 | OK
        let s = items(vec![Either::Right(1), Either::Right(2), Either::Left(0), Either::Right(3), Either::Left(0), Either::Right(4), Either::Right(5), Either::Left(7)]);
        let (rows, n, truncated, extra) = drain(s, 100, |q| *q).await.unwrap();
        assert_eq!((rows, n, truncated, extra), (vec![1, 2], 7, false, 2));
        // One set: nothing extra. A leading statement without rows (DML) is not a result set.
        let s = items(vec![Either::Left(3), Either::Right(1), Either::Left(0)]);
        assert_eq!(drain(s, 100, |q| *q).await.unwrap(), (vec![1], 3, false, 0));
        // The row cap applies to the first set.
        let s = items(vec![Either::Right(1), Either::Right(2), Either::Right(3), Either::Left(0)]);
        assert_eq!(drain(s, 2, |q| *q).await.unwrap(), (vec![1, 2], 0, true, 0));
    }

    #[test]
    fn transaction_tracking() {
        let pg = Dialect::Postgres;
        assert!(tx_state(false, "BEGIN", pg));
        assert!(tx_state(false, "start transaction isolation level serializable", pg));
        assert!(!tx_state(true, "COMMIT", pg));
        assert!(!tx_state(true, "rollback", pg));
        assert!(!tx_state(true, "END", pg));
        assert!(tx_state(true, "ROLLBACK TO SAVEPOINT a", pg));
        assert!(tx_state(true, "SELECT 1", pg));
        assert!(tx_state(true, "CREATE TABLE t(a int)", pg));
        assert!(!tx_state(false, "SELECT 1", pg));
        assert!(!tx_state(false, "BEGIN; INSERT INTO t VALUES (1); COMMIT", pg));
        assert!(tx_state(false, "SELECT 1; BEGIN", pg));
        let my = Dialect::MySql;
        assert!(!tx_state(true, "CREATE TABLE t(a int)", my));
        assert!(tx_state(true, "CREATE TEMPORARY TABLE t(a int)", my));
        assert!(!tx_state(true, "drop table t", my));
    }

    #[test]
    fn connect_timeout_message() {
        let e = connect_timeout_error(Some("localhost:25432"), Duration::from_millis(10_000));
        assert!(e.connection_lost);
        assert_eq!(e.connect_reason.unwrap().label(), "timeout");
        assert_eq!(
            e.message,
            "No response from localhost:25432 within 10 s. Check the driver and port (Postgres usually listens on 5432, MySQL / MariaDB on 3306, Elasticsearch on 9200, MongoDB on 27017)."
        );
        assert!(connect_timeout_error(None, Duration::from_millis(1500)).message.starts_with("No response from the server within 1.5 s."));
    }

    #[test]
    fn connection_reasons_never_include_driver_text() {
        use std::io::{Error, ErrorKind};
        for (kind, message, label) in [
            (ErrorKind::ConnectionRefused, "private address", "connection refused"),
            (ErrorKind::TimedOut, "private address", "timeout"),
            (ErrorKind::Other, "failed to lookup address information: private host", "host not found"),
            (ErrorKind::Other, "invalid peer certificate: private name", "TLS error"),
            (ErrorKind::Other, "private message", "other (check the connection in Siesta)"),
        ] {
            let e = DbError::from_sqlx(sqlx::Error::Io(Error::new(kind, message)), 0, 0);
            assert_eq!(e.connect_reason.unwrap().label(), label);
            assert!(e.message.contains(message));
        }
        let tls = DbError::from_sqlx(sqlx::Error::Tls("private TLS detail".into()), 0, 0);
        assert_eq!(tls.connect_reason.unwrap().label(), "TLS error");
        assert_eq!(ConnectReason::database("28P01", None).unwrap().label(), "authentication failed");
        assert_eq!(ConnectReason::database("28000", Some(1045)).unwrap().label(), "authentication failed");
        assert_eq!(ConnectReason::database("3D000", None).unwrap().label(), "unknown database");
        assert_eq!(ConnectReason::database("42000", Some(1049)).unwrap().label(), "unknown database");
        assert_eq!(ConnectReason::database("42000", Some(1044)), None);
    }

    #[test]
    fn errors_map_without_database() {
        let e = DbError::from_sqlx(sqlx::Error::Io(std::io::Error::other("boom")), 0, 0);
        assert!(e.connection_lost);
        let e = DbError::from_sqlx(sqlx::Error::RowNotFound, 0, 0);
        assert!(!e.connection_lost);
    }
}
