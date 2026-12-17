//! `siesta run` / `siesta exec`: pick statements, resolve the connection, confirm, execute, print.

use std::collections::BTreeMap;
use std::io::{IsTerminal, Read, Write};
use std::time::Duration;
use std::path::{Path, PathBuf};

use clap::Args;
use db_conn::{Connection, Connections, Driver};
use db_exec::{DbError, ExportError, ExportFormat, Page, PartFile, Writer};
use serde_json::Value;
use siesta_settings::{ConfirmDestructive, Settings};
use sql_split::{Bound, Dialect, Kind, Severity, SqlFile};

use crate::output::{Format, Item, YELLOW, item_json, item_text, paint, print_sql_error, put};
use crate::{CliError, runtime};

/// Default row limit of the CLI (the GUI pages; an agent rarely wants more).
const DEFAULT_MAX_ROWS: usize = 100;

/// `-c`; shared by `run`, `exec` and `schema`.
#[derive(Args, Clone, Default)]
pub struct ConnArgs {
    /// Connection name (overrides `-- @connection`)
    #[arg(short = 'c', long)]
    pub connection: Option<String>,
    /// Database on that server (overrides `-- @database` and the connection's default)
    #[arg(short = 'd', long)]
    pub database: Option<String>,
}

#[derive(Args, Clone, Default)]
pub struct ExecOpts {
    #[command(flatten)]
    pub conn: ConnArgs,
    #[arg(long, value_enum)]
    pub output: Option<Format>,
    /// Rows to return per statement [default: 100]; 0 = the `results.max_rows` cap
    #[arg(long, value_name = "N")]
    pub max_rows: Option<usize>,
    /// Skip confirmations: every statement on a `protected` connection, `-- @confirm`, and destructive
    /// statements when `run.confirm_destructive` asks
    #[arg(long)]
    pub yes: bool,
    /// Force the connection read-only: a safety default of the session (the server rejects writes,
    /// siesta refuses switching to read-write), not a security boundary; use a read-only DB user
    /// for real protection
    #[arg(long)]
    pub read_only: bool,
    /// Value of a `:name` / `:'name'` parameter of an SQL statement (repeatable)
    #[arg(long = "param", value_name = "NAME=VALUE", value_parser = parse_param)]
    pub params: Vec<(String, String)>,
}

fn parse_param(s: &str) -> Result<(String, String), String> {
    s.split_once('=').filter(|(n, _)| is_param_name(n)).map(|(n, v)| (n.to_string(), v.to_string())).ok_or_else(|| "expected NAME=VALUE; a name is letters, digits and _".into())
}

pub(crate) fn is_param_name(n: &str) -> bool {
    n.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

#[derive(Args)]
pub struct RunArgs {
    /// `.sql` file
    pub file: PathBuf,
    /// `@name`, `:LINE` or `#N`; none = every statement in file order
    pub statements: Vec<String>,
    #[command(flatten)]
    pub opts: ExecOpts,
}

#[derive(Args)]
pub struct ExecArgs {
    /// SQL text (one or several statements); read from stdin when omitted or `-`
    pub sql: Option<String>,
    #[command(flatten)]
    pub opts: ExecOpts,
}

#[derive(Args)]
pub struct ExportArgs {
    /// Query file; its statement is `STATEMENT`, or its only one
    #[arg(required_unless_present = "sql")]
    pub file: Option<PathBuf>,
    /// `@name`, `:LINE` or `#N`
    pub statement: Option<String>,
    /// One statement instead of a file (`-` reads stdin); needs `-c`
    #[arg(long, conflicts_with = "file", allow_hyphen_values = true)]
    pub sql: Option<String>,
    #[command(flatten)]
    pub conn: ConnArgs,
    /// [default: by the `--download` name, else csv]; MongoDB: json or jsonl
    #[arg(long, value_enum)]
    pub format: Option<FileFormat>,
    /// Value of a `:name` / `:'name'` parameter of an SQL statement (repeatable)
    #[arg(long = "param", value_name = "NAME=VALUE", value_parser = parse_param)]
    pub params: Vec<(String, String)>,
    /// Answer the `-- @confirm` question
    #[arg(long)]
    pub yes: bool,
    /// Force the connection read-only
    #[arg(long)]
    pub read_only: bool,
    /// Write to a new file of this name in ~/Downloads instead of stdout: `.csv`, `.json` or
    /// `.jsonl`, never over an existing file, at most 1 GiB
    #[arg(long, value_name = "NAME")]
    pub download: Option<String>,
}

#[derive(Clone, Copy, clap::ValueEnum)]
pub enum FileFormat {
    Csv,
    Json,
    Jsonl,
}

impl From<FileFormat> for ExportFormat {
    fn from(f: FileFormat) -> Self {
        match f {
            FileFormat::Csv => ExportFormat::Csv,
            FileFormat::Json => ExportFormat::Json,
            FileFormat::Jsonl => ExportFormat::Jsonl,
        }
    }
}

/// Settings and connections (both from the config dir).
pub(crate) struct Env {
    pub settings: Settings,
    pub conns: Connections,
}

impl Env {
    pub fn load() -> Env {
        Self::load_in(siesta_settings::config_dir().as_deref())
    }

    /// Like `load`, with the connections read from the config dir `config`.
    pub fn load_in(config: Option<&Path>) -> Env {
        let loaded = siesta_settings::Loaded::load();
        for e in &loaded.errors {
            eprintln!("{} {e}", paint("warning:", YELLOW, true));
        }
        if !agent_on_mcp() && let (Some(config), Some(keys)) = (config, siesta_settings::data_dir()) {
            Self::migrate_names(config, &keys);
        }
        let mut conns = config.map(Connections::load).unwrap_or_default();
        if agent_on_mcp() {
            // Config diagnostics can quote raw values, including expanded environment variables.
            conns.errors.clear();
            conns.warnings.clear();
        }
        for w in &conns.warnings {
            eprintln!("{} {w}", paint("warning:", YELLOW, true));
        }
        Env { settings: loaded.settings, conns }
    }

    /// Old connections whose names break the naming rules are renamed (and their `-- @connection`
    /// lines rewritten on disk); what happened goes to stderr, never stdout.
    fn migrate_names(config: &Path, keys: &Path) {
        let (renames, warnings) = db_conn::migrate_names(config, keys);
        for w in &warnings {
            eprintln!("{} {w}", paint("warning:", YELLOW, true));
        }
        if renames.is_empty() {
            return;
        }
        let (files, errors) = siesta_workspace::rewrite_connection_refs(&siesta_settings::collections_dir_in(config), &renames);
        let list: Vec<String> = renames.iter().map(|(o, n)| format!("{o} -> {n}")).collect();
        eprintln!("siesta: connections renamed to the new name rules: {}; updated `-- @connection` in {files} files", list.join(", "));
        for e in &errors {
            eprintln!("{} {e}", paint("warning:", YELLOW, true));
        }
    }

    pub fn pick(&self, name: &str) -> Result<Connection, CliError> {
        if let Some(c) = self.conns.connections.get(name) {
            return Ok(c.clone());
        }
        if let Some(e) = self.conns.errors.get(name) {
            return Err(CliError::new("invalid_connection", format!("connection '{name}': {e}"), 3));
        }
        let known = self.conns.names();
        let hint = if known.is_empty() { "no connections yet: create one in the Siesta app, or see `siesta connections`".to_string() } else { format!("available: {}", known.join(", ")) };
        Err(CliError::new("unknown_connection", format!("no connection '{name}'"), 3).hint(hint))
    }

    /// Flag, else the file's `-- @connection`, else an error.
    pub fn resolve(&self, flag: Option<&str>, directive: Option<&str>) -> Result<Connection, CliError> {
        match flag.or(directive) {
            Some(n) => self.pick(n),
            None => Err(CliError::new("no_connection", "no connection chosen", 3).hint("pass -c <name> or add `-- @connection <name>` at the top of the file")),
        }
    }
}

pub(crate) fn dialect_of(d: Driver) -> Dialect {
    db_exec::dialect(d)
}

/// A statement ready to run.
pub(crate) struct Job {
    pub name: Option<String>,
    pub line: usize,
    pub kind: Kind,
    /// What runs: the parameters' values are in.
    pub text: String,
    pub confirm: bool,
    pub bound: Bound,
    /// Values for MySQL's prepared statement, in placeholder order.
    pub mysql_args: Vec<String>,
    /// Parameter values as history keeps them.
    pub params: BTreeMap<String, String>,
}

pub(crate) fn kind_name(k: Kind) -> &'static str {
    match k {
        Kind::Query => "query",
        Kind::Read => "read",
        Kind::Other => "other",
    }
}

pub(crate) fn line_of(src: &str, offset: usize) -> usize {
    src[..offset.min(src.len())].matches('\n').count() + 1
}

/// Parse errors (unclosed string / comment / `$$`) are fatal, warnings go to stderr.
pub(crate) fn check_parse(src: &str, file: &SqlFile, path: Option<&Path>) -> Result<(), CliError> {
    for d in &file.diagnostics {
        let line = line_of(src, d.range.start);
        let at = |e: CliError| match path {
            Some(p) => e.at(p, Some(line)),
            None => e.at_line(line),
        };
        match d.severity {
            Severity::Error => return Err(at(CliError::new("parse_error", d.message.clone(), 3))),
            Severity::Warning => eprintln!("{} {}line {line}: {}", paint("warning:", YELLOW, true), path.map(|p| format!("{}: ", p.display())).unwrap_or_default(), d.message),
        }
    }
    Ok(())
}

/// Index of a statement: `@name` (the `@` is optional), `:LINE` (any line; a line between
/// statements belongs to the previous one, like the cursor in the editor) or `#N` (1-based).
pub(crate) fn find(src: &str, file: &SqlFile, addr: &str, path: &Path) -> Result<usize, CliError> {
    let sts = &file.statements;
    let found = if let Some(l) = addr.strip_prefix(':') {
        let lines = src.split('\n').count();
        l.parse::<usize>().ok().filter(|l| (1..=lines).contains(l)).filter(|_| !sts.is_empty()).map(|l| {
            let offset: usize = src.split_inclusive('\n').take(l - 1).map(str::len).sum();
            sts.partition_point(|s| s.range.start <= offset).saturating_sub(1)
        })
    } else if let Some(n) = addr.strip_prefix('#') {
        n.parse::<usize>().ok().filter(|n| (1..=sts.len()).contains(n)).map(|n| n - 1)
    } else {
        let name = addr.strip_prefix('@').unwrap_or(addr);
        sts.iter().position(|s| s.name.as_deref() == Some(name))
    };
    found.ok_or_else(|| {
        let names: Vec<&str> = sts.iter().filter_map(|s| s.name.as_deref()).collect();
        CliError::new("statement_not_found", format!("no statement '{addr}'"), 3)
            .at(path, None)
            .hint(format!("use a name ({}), :LINE or #N (1..={})", names.join(", "), sts.len()))
    })
}

/// Exit code of a failed statement: 2 when the connection is gone, 4 when siesta refused it
/// (the `read_only` guard), 5 for an SQL error.
pub(crate) fn sql_exit(e: &DbError) -> u8 {
    if e.connection_lost {
        2
    } else if e.refused {
        4
    } else {
        5
    }
}

/// The exit code of a batch is the first error's (later errors, with `stop_on_error` off, keep it).
fn first_exit(so_far: u8, e: &DbError) -> u8 {
    if so_far == 0 { sql_exit(e) } else { so_far }
}

fn ask(question: &str) -> bool {
    eprint!("{question} [y/N] ");
    let mut s = String::new();
    std::io::stdin().read_line(&mut s).is_ok() && matches!(s.trim(), "y" | "Y" | "yes")
}

/// Refuses (exit 4) or, in a terminal, asks, for every statement that needs confirmation.
/// Runs before anything executes, so a refusal never leaves a half-run batch.
fn confirm(env: &Env, conn: &Connection, jobs: &[Job], file: Option<&Path>, yes: bool, agent_on_protected: bool) -> Result<(), CliError> {
    let policy = env.settings.run.confirm_destructive;
    let interactive = !agent() && std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
    for j in jobs {
        // `protected` connections confirm every non-read statement; the policy only matters elsewhere
        // (`protected` in the policy means that same flag, so it adds nothing for the others).
        let on_protected = conn.protected && !agent_on_protected && j.kind.needs_protected_confirm();
        let reason = if on_protected {
            Some("protected connection")
        } else if j.confirm {
            Some("marked -- @confirm")
        } else if policy == ConfirmDestructive::Always && agent() {
            // Any write: `DO $$ … DROP … $$`, `PREPARE` or `DELETE … WHERE true` would pass for harmless.
            sql_split::read_only_violation(&j.text, dialect_of(conn.driver)).map(|_| "run.confirm_destructive is `always`: an agent's writes are for the user")
        } else if policy == ConfirmDestructive::Always {
            sql_split::destructive_reason(&j.text, dialect_of(conn.driver))
        } else {
            None
        };
        let Some(reason) = reason else { continue };
        if yes && on_protected && !interactive {
            // `--yes` cannot answer for a person: whoever is not at a terminal (an agent's shell, a
            // script) never gets a non-read statement through on protected; run it in a terminal.
            let err = CliError::new("protected_needs_terminal", format!("statement at line {} on '{}' changes a protected connection: --yes is not accepted without a terminal", j.line, conn.name), 4);
            let err = match file {
                Some(p) => err.at(p, Some(j.line)),
                None => err.at_line(j.line),
            };
            return Err(err.hint("ask the user to run it in a terminal, where it asks [y/N]"));
        }
        if yes {
            continue;
        }
        let first = j.text.lines().next().unwrap_or("");
        if interactive && ask(&format!("{} on '{}' ({reason}): {first}\nRun?", paint("confirm", YELLOW, true), conn.name)) {
            continue;
        }
        let err = CliError::new(
            if interactive { "cancelled" } else { "confirmation_required" },
            format!("statement at line {} on '{}' needs confirmation: {reason}", j.line, conn.name),
            4,
        );
        let err = match file {
            Some(p) => err.at(p, Some(j.line)),
            None => err.at_line(j.line),
        };
        return Err(if interactive { err } else { err.hint(if agent() { "ask the user to run it" } else { "pass --yes to run it" }) });
    }
    Ok(())
}

/// Whether this process was started by `siesta mcp` (an agent, not a person at a shell).
pub(crate) fn agent_on_mcp() -> bool {
    std::env::var_os(crate::mcp::AGENT_ENV).is_some()
}

/// An agent runs this process: `siesta mcp`, or a Claude Code shell (`CLAUDECODE`). It gets the MCP
/// rules there too: on protected only reads, and nobody answers a confirmation for
/// it — not `--yes`, not a terminal faked with `script`, which made `--yes` pass on protected.
// ponytail: one agent's variable; `env -u CLAUDECODE` is a deliberate way around it, which only a
// read-only database user stops.
pub(crate) fn agent() -> bool {
    agent_on_mcp() || std::env::var_os("CLAUDECODE").is_some()
}

/// Effective row limit: the flag (default 100), never above `results.max_rows`.
pub(crate) fn row_limit(flag: Option<usize>, hard: usize) -> usize {
    let hard = hard.max(1);
    match flag {
        None => DEFAULT_MAX_ROWS.min(hard),
        Some(0) => hard,
        Some(n) => n.min(hard),
    }
}

/// Everything that can refuse a batch, before anything runs: `read_only` (also what an agent gets
/// on `protected`) and the confirmations.
fn authorize(env: &Env, conn: &mut Connection, jobs: &[Job], file: Option<&Path>, read_only: bool, yes: bool) -> Result<(), CliError> {
    conn.read_only |= read_only;
    // An agent on protected only reads: the connection is read-only for it (client check and server
    // session), so data it reads can't talk it into a change; the user runs changes themselves.
    let agent_on_protected = conn.protected && agent();
    let refused = if conn.read_only { "read_only_refused" } else { "protected_refused" };
    conn.read_only |= agent_on_protected;
    let at = |err: CliError, line: usize| match file {
        Some(p) => err.at(p, Some(line)),
        None => err.at_line(line),
    };
    // On a read-only connection `read_only_check` below refuses these with its own code.
    if agent() && !conn.read_only {
        for j in jobs {
            db_exec::agent_check(&j.text, dialect_of(conn.driver)).map_err(|e| at(CliError::new("agent_refused", e.message, 4), j.line))?;
        }
    }
    // The same refusal as the session's, before anything runs.
    if agent_on_protected {
        for j in jobs {
            if let Err(e) = db_exec::timeout_change_check(&j.text, dialect_of(conn.driver)) {
                let err = CliError::new("protected_refused", e.message, 4).hint("ask the user to run it");
                return Err(match file {
                    Some(p) => err.at(p, Some(j.line)),
                    None => err.at_line(j.line),
                });
            }
        }
    }
    if conn.read_only {
        // Before any confirmation and before anything runs: a refusal never leaves a half-run batch.
        for j in jobs {
            let dialect = dialect_of(conn.driver);
            if let Err(e) = db_exec::read_only_check(&j.text, dialect) {
                let err = if refused == "protected_refused" {
                    let m = e.message.replacen("Read-only connection", "Protected connection (an agent only reads)", 1);
                    CliError::new(refused, m, 4).hint("ask the user to run it")
                } else {
                    CliError::new(refused, e.message, 4)
                };
                return Err(match file {
                    Some(p) => err.at(p, Some(j.line)),
                    None => err.at_line(j.line),
                });
            }
            // A person can manage a read-only transaction. An agent only sends reads.
            if agent() && dialect == Dialect::MySql && j.kind == Kind::Other {
                return Err(at(CliError::new(refused, "An agent on this connection can only run reads, not session or transaction commands", 4), j.line));
            }
        }
    }
    if agent() && let Some(config) = siesta_settings::config_dir() {
        // The same statement given as text, or from a copy of the file, is still a marked one.
        // ponytail: a reworded statement is another one; only `protected` / `read_only` stop that.
        let texts: Vec<&str> = jobs.iter().map(|j| j.bound.template.as_str()).collect();
        if let Some((i, marked)) = siesta_workspace::marked_confirm(&siesta_settings::collections_dir_in(&config), &texts, dialect_of(conn.driver)) {
            let m = format!("statement at line {} on '{}' needs confirmation: marked -- @confirm in {}", jobs[i].line, conn.name, marked.display());
            return Err(at(CliError::new("confirmation_required", m, 4), jobs[i].line).hint("ask the user to run it"));
        }
    }
    confirm(env, conn, jobs, file, yes && !agent(), agent_on_protected)
}

/// The history of this run, marked `cli` / `mcp`; one that cannot be opened only warns.
fn history(env: &Env) -> Option<db_exec::history::Store> {
    siesta_settings::data_dir().and_then(|b| db_exec::history::Store::open(&b).inspect_err(|e| eprintln!("{} history disabled: {e}", paint("warning:", YELLOW, true))).ok()).map(|mut h| {
        h.total = env.settings.history.total;
        h
    })
}

fn source() -> &'static str {
    if agent_on_mcp() { "mcp" } else { "cli" }
}

type Signals = Option<(tokio::signal::unix::Signal, tokio::signal::unix::Signal)>;

/// From here SIGINT / SIGTERM cancel the running statement on the server instead of killing the
/// process (the server would go on running it).
fn signals(rt: &tokio::runtime::Runtime) -> Signals {
    use tokio::signal::unix::{SignalKind, signal};
    let _rt = rt.enter();
    signal(SignalKind::interrupt()).ok().zip(signal(SignalKind::terminate()).ok())
}

/// Runs `f`; a signal cancels its statement (setting `stopped`) and waits for it to end. A second
/// signal exits at once, removing the unfinished file `part`.
async fn cancellable<T>(f: impl Future<Output = T>, cancel: &db_exec::CancelHandle, signals: &mut Signals, stopped: &mut bool, part: Option<&Path>) -> T {
    tokio::pin!(f);
    tokio::select! {
        r = &mut f => return r,
        _ = stop_signal(signals) => *stopped = true,
    }
    // Repeated: a cancel that reaches the server before the statement does is a no-op.
    loop {
        let _ = cancel.cancel().await;
        tokio::select! {
            r = &mut f => return r,
            _ = stop_signal(signals) => {
                // `exit` runs no destructors.
                if let Some(p) = part {
                    let _ = std::fs::remove_file(p);
                }
                std::process::exit(130)
            }
            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
        }
    }
}

/// Opens the session, runs the jobs in order and prints one result per statement.
/// JSON: one object, or an array for several statements; JSON lines: one object per line.
pub(crate) fn execute(env: &Env, mut conn: Connection, file: Option<&Path>, jobs: Vec<Job>, o: &ExecOpts, format: Format, out: &mut dyn Write) -> Result<u8, CliError> {
    if jobs.is_empty() {
        return Err(CliError::new("no_statements", "nothing to run", 3));
    }
    authorize(env, &mut conn, &jobs, file, o.read_only, o.yes)?;
    let cap = row_limit(o.max_rows, env.settings.results.max_rows);
    let rt = runtime();
    let mut session = crate::connect(&rt, env, &conn)?;
    session.max_rows = cap;
    let page = Page { size: cap as u64, ..Page::default() };
    let file_name = file.map(|p| p.display().to_string());
    // SQLite stores an absolute file path here. Keep it in local history only.
    let database = if agent_on_mcp() && conn.driver == Driver::Sqlite { None } else { conn.database.as_deref() };
    let (mut exit, mut items) = (0, Vec::new());
    // Every statement that ran is recorded like a GUI run, marked `cli` or `mcp`; SQL from `exec`
    // has no file.
    let source = source();
    let history_file = file.map(|p| std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf())).unwrap_or_default();
    let history = history(env);
    // A signal also stops the run: later statements do not run.
    let mut signals = signals(&rt);
    let cancel = session.cancel_handle();
    let mut stopped = false;
    for (n, j) in jobs.iter().enumerate() {
        // Shown as running in the app's History until this iteration ends (after `record`).
        let _running = history.as_ref().and_then(|h| {
            let entry = db_exec::history::Entry { source: source.into(), line: j.line, connection: conn.name.clone(), database: conn.database.clone(), sql: j.bound.template.clone(), params: j.params.clone(), ..Default::default() };
            h.begin(&history_file, entry).inspect_err(|e| eprintln!("{} history: {e}", paint("warning:", YELLOW, true))).ok()
        });
        let mut result = rt.block_on(cancellable(session.run_with_args(&j.text, j.kind, &page, &j.mysql_args), &cancel, &mut signals, &mut stopped, None));
        if let Ok(outcome) = &mut result {
            for (i, col) in outcome.columns.iter_mut().enumerate() {
                // With no rows, MySQL 5.7 and MariaDB describe markers before
                // seeing their bound values. Keep actual binary expressions binary.
                if outcome.rows.is_empty() && col.type_name == "VARBINARY" && j.bound.mysql_labels.string_parameter(i) {
                    col.type_name = "VARCHAR".into();
                }
                let name = j.bound.mysql_labels.name(i, &col.name);
                if name != col.name {
                    col.name = name.to_owned();
                }
            }
        }
        // An error position counts in the text that ran: give it in the text as written.
        let result = result.map_err(|e| {
            let mut e = crate::query_error(e);
            if agent_on_mcp() && e.connection_lost && j.kind == Kind::Other {
                e.hint = Some("The statement may have run. Check before retrying.".into());
            }
            e.position = e.position.map(|p| j.bound.position(p));
            e
        });
        let item = Item { file: file_name.as_deref(), name: j.name.as_deref(), line: j.line, connection: &conn.name, database, result: &result, max_rows: cap };
        if let Err(e) = &result {
            exit = first_exit(exit, e);
        }
        if let Some(h) = &history {
            let entry = db_exec::history::Entry {
                source: source.into(),
                line: j.line,
                connection: conn.name.clone(),
                database: conn.database.clone(),
                sql: j.bound.template.clone(),
                params: j.params.clone(),
                duration_ms: result.as_ref().map_or(0, |o| o.duration.as_millis() as u64),
                rows: result.as_ref().ok().filter(|o| o.rows_affected.is_none()).map(|o| o.rows.len() as u64),
                affected: result.as_ref().ok().and_then(|o| o.rows_affected),
                error: result.as_ref().err().map(|e| j.bound.scrub(&e.to_string())),
                ..Default::default()
            };
            if let Err(e) = h.record(&history_file, entry) {
                eprintln!("{} history: {e}", paint("warning:", YELLOW, true));
            }
        }
        match format {
            Format::Table | Format::Csv => {
                let heading = (jobs.len() > 1).then(|| format!("-- {} (line {})", j.name.as_deref().unwrap_or_else(|| j.bound.template.lines().next().unwrap_or("")), j.line));
                if n > 0 {
                    put(out, "");
                }
                item_text(&item, format, heading, out);
                if let Err(e) = &result {
                    print_sql_error(e);
                }
            }
            Format::Jsonl => put(out, item_json(&item).to_string()),
            Format::Json => items.push(item_json(&item)),
        }
        if stopped || (result.is_err() && env.settings.run.stop_on_error) {
            break;
        }
    }
    if format == Format::Json {
        let v = match <[Value; 1]>::try_from(items) {
            Ok([one]) => one,
            Err(many) => Value::Array(many),
        };
        put(out, v.to_string());
    }
    rt.block_on(session.close());
    Ok(exit)
}

/// SIGINT or SIGTERM; never, if the handlers could not be installed.
async fn stop_signal(s: &mut Option<(tokio::signal::unix::Signal, tokio::signal::unix::Signal)>) {
    match s {
        Some((int, term)) => tokio::select! { _ = int.recv() => {}, _ = term.recv() => {} },
        None => std::future::pending().await,
    }
}

/// `siesta run`.
pub(crate) fn run(a: RunArgs, out: &mut dyn Write) -> Result<u8, CliError> {
    let format = Format::resolve(a.opts.output);
    let src = crate::read_query(&a.file)?;
    let env = Env::load();
    // The directive is the same in both SQL dialects; the real dialect needs the connection.
    let top = sql_split::split(&src, siesta_workspace::file_dialect(&a.file));
    let conn = env.resolve(a.opts.conn.connection.as_deref(), top.connection.as_deref()).map_err(|e| e.at(&a.file, None))?;
    if let Some(m) = siesta_workspace::mismatch(&a.file, dialect_of(conn.driver)) {
        return Err(CliError::new("connection_mismatch", format!("connection '{}' can't run this file: {m}", conn.name), 3).at(&a.file, None));
    }
    // Flag, else `-- @database`, else the connection's own default.
    let conn = conn.with_database(a.opts.conn.database.as_deref().or(top.database.as_deref()));
    let file = sql_split::split(&src, dialect_of(conn.driver));
    check_parse(&src, &file, Some(&a.file))?;
    let picked: Vec<usize> = if a.statements.is_empty() {
        (0..file.statements.len()).collect()
    } else {
        a.statements.iter().map(|s| find(&src, &file, s, &a.file)).collect::<Result<_, _>>()?
    };
    if picked.is_empty() {
        return Err(CliError::new("no_statements", "no statements in file", 3).at(&a.file, None));
    }
    let jobs = jobs(&src, &file, &picked, dialect_of(conn.driver), &a.opts, Some(&a.file))?;
    execute(&env, conn, Some(&a.file), jobs, &a.opts, format, out)
}

/// The statements to run, with `--param` values (in a terminal, missing ones are asked for) put
/// in: everything after this — the read-only check, the confirmation — sees what will run.
fn jobs(src: &str, file: &SqlFile, picked: &[usize], dialect: Dialect, o: &ExecOpts, path: Option<&Path>) -> Result<Vec<Job>, CliError> {
    let at = |e: CliError, line: usize| match path {
        Some(p) => e.at(p, Some(line)),
        None => e.at_line(line),
    };
    if !o.params.is_empty() && !dialect.is_sql() {
        return Err(CliError::new("params_unsupported", "--param works with SQL statements only", 3));
    }
    let mut values: BTreeMap<String, String> = o.params.iter().cloned().collect();
    let statements: Vec<_> = picked.iter().map(|&i| &file.statements[i]).collect();
    let names = sql_split::param_names(statements.iter().copied());
    for n in values.keys().filter(|n| !names.contains(n)) {
        eprintln!("{} --param {n}: no statement here has :{n}", paint("warning:", YELLOW, true));
    }
    let missing: Vec<&String> = names.iter().filter(|n| !values.contains_key(*n)).collect();
    if !missing.is_empty() {
        if agent() || !std::io::stdin().is_terminal() || !std::io::stderr().is_terminal() {
            let line = statements.iter().find(|s| s.params.iter().any(|p| &p.name == missing[0])).map_or(1, |s| s.line);
            let err = CliError::new("missing_param", format!("no value for :{}", missing[0]), 3);
            let hint = missing.iter().map(|n| format!("--param {n}=…")).collect::<Vec<_>>().join(" ");
            return Err(at(err, line).hint(format!("pass {hint}")));
        }
        for n in missing {
            let label = format!("{n}: ");
            let answer = if sql_split::is_secret_param(n) {
                rpassword::prompt_password(label)
            } else {
                eprint!("{label}");
                let mut s = String::new();
                std::io::stdin().read_line(&mut s).map(|_| s.trim_end_matches(['\r', '\n']).to_string())
            };
            values.insert(n.clone(), answer.map_err(|e| CliError::new("io_error", e.to_string(), 3))?);
        }
    }
    statements
        .into_iter()
        .map(|st| {
            let mysql_agent = agent() && dialect == Dialect::MySql;
            if mysql_agent && sql_split::mysql_marker_count(st.text(src)) != 0 {
                return Err(at(CliError::new("param_rejected", "Unbound MySQL marker '?'. Use a :name parameter.", 3), st.line));
            }
            let (bound, mysql_args) = if mysql_agent && st.kind != Kind::Other {
                sql_split::bind_mysql_read(src, st, &values)
            } else {
                sql_split::bind(src, st, dialect, &values).map(|b| (b, Vec::new()))
            }.map_err(|e| at(CliError::new("param_rejected", e.to_string(), 3), st.line))?;
            let params = sql_split::shown_params(&st.params, &values);
            Ok(Job { name: st.name.clone(), line: st.line, kind: st.kind, text: bound.text.clone(), confirm: st.confirm, bound, mysql_args, params })
        })
        .collect()
}

/// `siesta exec`.
pub(crate) fn exec(a: ExecArgs, out: &mut dyn Write) -> Result<u8, CliError> {
    let format = Format::resolve(a.opts.output);
    let sql = match a.sql.as_deref() {
        Some(s) if s != "-" => s.to_string(),
        _ if std::io::stdin().is_terminal() => return Err(CliError::new("no_sql", "no SQL given", 3).hint("pass it as an argument or on stdin")),
        _ => {
            let mut s = String::new();
            std::io::stdin().read_to_string(&mut s).map_err(|e| CliError::new("io_error", e.to_string(), 3))?;
            s
        }
    };
    let env = Env::load();
    let conn = env.resolve(a.opts.conn.connection.as_deref(), None)?.with_database(a.opts.conn.database.as_deref());
    let file = sql_split::split(&sql, dialect_of(conn.driver));
    check_parse(&sql, &file, None)?;
    let all: Vec<usize> = (0..file.statements.len()).collect();
    let jobs = jobs(&sql, &file, &all, dialect_of(conn.driver), &a.opts, None)?;
    execute(&env, conn, None, jobs, &a.opts, format, out)
}

/// The most `--download` writes.
const MAX_DOWNLOAD: u64 = 1 << 30;

/// `--download NAME` as a path: a plain, visible file name with an export extension, in
/// `~/Downloads`. The MCP tool relies on these limits.
fn download_target(name: &str) -> Result<(PathBuf, ExportFormat), CliError> {
    let bad = |m: &str| CliError::new("bad_file_name", format!("'{name}': {m}"), 3);
    // Invisible format characters can make a name read as another one (U+202E shows `.csv` as `.html`).
    let hidden = |c: char| c.is_control() || matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}');
    if name.is_empty() || name.len() > 200 || name.starts_with('.') || name.contains(['/', '\\']) || name.chars().any(hidden) {
        return Err(bad("give a plain file name: no folders, no leading dot"));
    }
    let format = ExportFormat::of(Path::new(name)).ok_or_else(|| bad("the name ends in .csv, .json or .jsonl"))?;
    let home = std::env::home_dir().ok_or_else(|| CliError::new("io_error", "no home directory", 3))?;
    Ok((home.join("Downloads").join(name), format))
}

fn file_error(target: &Path, e: std::io::Error) -> CliError {
    if e.kind() == std::io::ErrorKind::AlreadyExists {
        CliError::new("file_exists", format!("{} already exists: files are never overwritten", target.display()), 3).hint("pick another name")
    } else {
        CliError::new("io_error", format!("{}: {e}", target.display()), 3)
    }
}

/// `siesta export`: every row of one read, to stdout or to a new file in `~/Downloads`.
pub(crate) fn export(a: ExportArgs, out: &mut dyn Write) -> Result<u8, CliError> {
    let download = a.download.as_deref().map(download_target).transpose()?;
    let format = match (&download, a.format.map(ExportFormat::from)) {
        (Some((_, by_name)), Some(f)) if *by_name != f => return Err(CliError::new("bad_argument", format!("--format {} does not match the file name", f.name()), 3)),
        (Some((_, by_name)), _) => *by_name,
        (None, f) => f.unwrap_or(ExportFormat::Csv),
    };
    // Before the query runs; publishing decides again, atomically.
    if let Some((target, _)) = &download
        && target.symlink_metadata().is_ok()
    {
        return Err(file_error(target, std::io::ErrorKind::AlreadyExists.into()));
    }
    let env = Env::load();
    let path = a.file.as_deref();
    let src = match (path, a.sql.as_deref()) {
        (Some(f), _) => crate::read_query(f)?,
        (None, Some("-")) => {
            let mut s = String::new();
            std::io::stdin().read_to_string(&mut s).map_err(|e| CliError::new("io_error", e.to_string(), 3))?;
            s
        }
        (None, sql) => sql.unwrap_or_default().to_string(),
    };
    let top = path.map(|f| sql_split::split(&src, siesta_workspace::file_dialect(f)));
    let mut conn = env.resolve(a.conn.connection.as_deref(), top.as_ref().and_then(|t| t.connection.as_deref()))?;
    if let Some(f) = path
        && let Some(m) = siesta_workspace::mismatch(f, dialect_of(conn.driver))
    {
        return Err(CliError::new("connection_mismatch", format!("connection '{}' can't run this file: {m}", conn.name), 3).at(f, None));
    }
    conn = conn.with_database(a.conn.database.as_deref().or(top.as_ref().and_then(|t| t.database.as_deref())));
    let dialect = dialect_of(conn.driver);
    let file = sql_split::split(&src, dialect);
    check_parse(&src, &file, path)?;
    let picked = match (&a.statement, path) {
        (Some(s), Some(f)) => find(&src, &file, s, f)?,
        _ if file.statements.len() == 1 => 0,
        _ => return Err(CliError::new("one_statement", format!("export takes one statement, there are {}", file.statements.len()), 3).hint("name it: @name, :LINE or #N")),
    };
    let o = ExecOpts { params: a.params.clone(), ..Default::default() };
    let jobs = jobs(&src, &file, &[picked], dialect, &o, path)?;
    let job = &jobs[0];
    if job.kind == Kind::Other {
        return Err(CliError::new("not_a_read", "only reads can be exported: this statement would run again", 3).at_line(job.line));
    }
    authorize(&env, &mut conn, &jobs, path, a.read_only || (agent_on_mcp() && dialect == Dialect::MySql), a.yes)?;

    let mut part = download.as_ref().map(|(target, _)| {
        std::fs::create_dir_all(target.parent().unwrap_or(Path::new("."))).and_then(|()| PartFile::create(target, MAX_DOWNLOAD)).map_err(|e| file_error(target, e))
    }).transpose()?;
    let part_path = part.as_ref().map(|p| p.path().to_path_buf());
    let rt = runtime();
    let mut session = crate::connect(&rt, &env, &conn)?;
    let history = history(&env);
    let history_file = path.map(|p| std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf())).unwrap_or_default();
    let to = download.as_ref().map_or("stdout".to_string(), |(t, _)| t.display().to_string());
    let entry = db_exec::history::Entry { source: source().into(), line: job.line, connection: conn.name.clone(), database: conn.database.clone(), sql: job.bound.template.clone(), params: job.params.clone(), export: Some(format!("{} → {to}", format.name())), ..Default::default() };
    let _running = history.as_ref().and_then(|h| h.begin(&history_file, entry.clone()).inspect_err(|e| eprintln!("{} history: {e}", paint("warning:", YELLOW, true))).ok());
    let started = std::time::Instant::now();
    let mut signals = signals(&rt);
    let cancel = session.cancel_handle();
    let sink: Box<dyn Write + '_> = match &mut part {
        Some(p) => Box::new(p),
        None => Box::new(std::io::BufWriter::new(&mut *out)),
    };
    let mut writer = Writer::new(sink, format).with_mysql_labels(job.bound.mysql_labels.clone());
    let progress = std::sync::atomic::AtomicU64::new(0);
    let page = Page::default();
    let result = rt.block_on(cancellable(session.export_with_args(&job.text, job.kind, &page, &job.mysql_args, &mut writer, &progress), &cancel, &mut signals, &mut false, part_path.as_deref()));
    let result = result.and_then(|()| writer.finish().map(|(sink, rows)| { drop(sink); rows }).map_err(ExportError::from));
    // The reader went away (`| head`): not a failure.
    if download.is_none()
        && matches!(&result, Err(ExportError::Write(e)) if e.kind() == std::io::ErrorKind::BrokenPipe)
    {
        return Ok(0);
    }
    let result = result.map_err(|e| match e {
        ExportError::Db(e) => {
            let mut e = crate::query_error(e);
            e.position = e.position.map(|p| job.bound.position(p));
            let code = if e.connection_lost { "connection_lost" } else if e.refused { "read_only_refused" } else { "sql_error" };
            CliError::new(code, e.to_string(), sql_exit(&e))
        }
        e => CliError::new("export_failed", e.to_string(), 3),
    });
    let result = result.and_then(|rows| match (part.take(), &download) {
        (Some(p), Some((target, _))) => p.publish(false).map(|()| rows).map_err(|e| file_error(target, e)),
        _ => Ok(rows),
    });
    if let Some(h) = &history {
        let entry = db_exec::history::Entry { duration_ms: started.elapsed().as_millis() as u64, rows: result.as_ref().ok().copied(), error: result.as_ref().err().map(|e| job.bound.scrub(&e.message)), ..entry };
        if let Err(e) = h.record(&history_file, entry) {
            eprintln!("{} history: {e}", paint("warning:", YELLOW, true));
        }
    }
    let rows = result?;
    rt.block_on(session.close());
    if let Some((target, _)) = &download {
        put(out, serde_json::json!({ "path": target.display().to_string(), "rows": rows }).to_string());
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PG: Dialect = Dialect::Postgres;

    #[test]
    fn statement_addresses() {
        let src = "-- @name one\nSELECT 1;\n\n-- @name two\nSELECT 2\n  FROM t;\n\nSELECT 3;\n";
        let file = sql_split::split(src, PG);
        let p = Path::new("a.sql");
        let at = |a: &str| find(src, &file, a, p).ok();
        assert_eq!([at("one"), at("@two"), at("#3"), at("#1")], [Some(0), Some(1), Some(2), Some(0)]);
        // :LINE: any line of the statement, a blank line belongs to the previous one.
        assert_eq!([at(":2"), at(":3"), at(":5"), at(":6"), at(":7"), at(":8"), at(":1")], [Some(0), Some(0), Some(1), Some(1), Some(1), Some(2), Some(0)]);
        assert_eq!([at("#0"), at("#4"), at(":0"), at(":99"), at("nope"), at(":x")], [None; 6]);
        let e = find(src, &file, "nope", p).unwrap_err();
        assert_eq!(e.exit, 3);
        assert!(e.hint.unwrap().contains("one, two"));
    }

    #[test]
    fn exit_codes_of_sql_errors() {
        assert_eq!(sql_exit(&DbError { code: Some("42P01".into()), ..Default::default() }), 5);
        assert_eq!(sql_exit(&DbError { message: "decode".into(), ..Default::default() }), 5);
        assert_eq!(sql_exit(&DbError { connection_lost: true, ..Default::default() }), 2);
        assert_eq!(sql_exit(&DbError { refused: true, ..Default::default() }), 4);
    }

    #[test]
    fn batch_exit_code_is_the_first_errors() {
        let sql = DbError { code: Some("42P01".into()), ..Default::default() };
        let lost = DbError { connection_lost: true, ..Default::default() };
        // stop_on_error = false: a later, "bigger" code must not replace the first one.
        assert_eq!(first_exit(first_exit(0, &sql), &lost), 5);
        assert_eq!(first_exit(first_exit(0, &lost), &sql), 2);
        assert_eq!(first_exit(0, &sql), 5);
    }

    #[test]
    fn row_limits() {
        assert_eq!([row_limit(None, 10_000), row_limit(None, 50), row_limit(Some(0), 500), row_limit(Some(7), 500), row_limit(Some(9999), 500)], [100, 50, 500, 7, 500]);
    }

    fn env() -> Env {
        Env { settings: Settings::default(), conns: Connections::default() }
    }

    fn conn(name: &str, read_only: bool, protected: bool) -> Connection {
        let dir = std::env::temp_dir().join(format!("siesta-cli-unit-{}-{}", std::process::id(), name));
        std::fs::create_dir_all(dir.join("connections")).unwrap();
        std::fs::write(dir.join(format!("connections/{name}.json")), format!(r#"{{"driver":"postgres","host":"h","protected":{protected}}}"#)).unwrap();
        let mut c = Connections::load(&dir).connections.remove(name).unwrap();
        c.read_only = read_only;
        std::fs::remove_dir_all(&dir).ok();
        c
    }

    fn job_of(sql: &str, confirm: bool) -> Job {
        let file = sql_split::split(sql, PG);
        let bound = sql_split::bind(sql, &file.statements[0], PG, &BTreeMap::new()).unwrap();
        Job { name: None, line: 1, kind: Kind::Other, text: sql.into(), confirm, bound, mysql_args: Vec::new(), params: BTreeMap::new() }
    }

    #[test]
    fn confirmation_rules() {
        // Not a terminal in tests: confirmation means refusal (exit 4) unless --yes.
        let refused = |e: &Env, c: &Connection, j: Job, yes| confirm(e, c, &[j], None, yes, false).err().map(|e| e.exit);
        let e = env();
        let protected = conn("prod-db", false, true);
        let dev = conn("dev-db", false, false);
        let ro = conn("dev-ro", true, false);
        // A protected connection confirms every non-read statement; reads (Query / Read) run freely.
        assert!(protected.protected && !dev.protected);
        let read = |sql: &str, kind| Job { kind, ..job_of(sql, false) };
        assert_eq!(refused(&e, &protected, read("SELECT 1", Kind::Query), false), None);
        assert_eq!(refused(&e, &protected, read("SHOW x", Kind::Read), false), None);
        assert_eq!(refused(&e, &protected, job_of("SELECT 1", true), false), Some(4)); // `-- @confirm` still asks
        assert_eq!(refused(&e, &protected, job_of("DELETE FROM t WHERE id = 1", false), false), Some(4));
        // `--yes` is not accepted on protected without a terminal (tests have none); elsewhere it is.
        assert_eq!(refused(&e, &protected, job_of("DELETE FROM t", false), true), Some(4));
        // A read marked `-- @confirm` is not a protected change: `--yes` answers it.
        assert_eq!(refused(&e, &protected, Job { confirm: true, ..read("SELECT 1", Kind::Query) }, true), None);
        // Neither a read-only nor a plain connection does, by default.
        assert_eq!(refused(&e, &ro, job_of("DROP TABLE t", false), false), None);
        assert_eq!(refused(&e, &dev, job_of("DROP TABLE t", false), false), None);
        assert_eq!(refused(&e, &dev, job_of("SELECT 1", true), false), Some(4));
        assert_eq!(refused(&e, &dev, job_of("SELECT 1", true), true), None);
        let mut always = env();
        always.settings.run.confirm_destructive = ConfirmDestructive::Always;
        assert_eq!(refused(&always, &dev, job_of("TRUNCATE t", false), false), Some(4));
        assert_eq!(refused(&always, &dev, job_of("SELECT 1", false), false), None);
        // `never` does not switch the protected rule off.
        let mut never = env();
        never.settings.run.confirm_destructive = ConfirmDestructive::Never;
        assert_eq!(refused(&never, &protected, job_of("TRUNCATE t", false), false), Some(4));
        assert_eq!(refused(&never, &dev, job_of("TRUNCATE t", false), false), None);
    }
}
