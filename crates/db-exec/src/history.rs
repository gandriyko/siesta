//! Execution history: one folder `<base>/history/` (base is `~/.siesta`), one `<id>.json` per
//! executed statement — its file, text, connection, database, time, duration, row count or error.
//! Result data is never stored (it can be large and sensitive).

use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Entry {
    pub id: String,
    /// RFC 3339, UTC.
    pub time: String,
    /// `gui` / `cli` / `mcp` (a run by an agent through `siesta mcp`).
    pub source: String,
    /// The file it ran in, absolute; empty for SQL from `siesta exec` / MCP `sql`.
    pub file: String,
    /// 1-based line of the statement when it ran.
    pub line: usize,
    pub connection: String,
    /// The database it ran on (`None`: the connection's default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    /// As written; the values of its `:name` parameters are in `params`.
    pub sql: String,
    /// Parameter values it ran with; secret-looking names hold `••••`.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub params: std::collections::BTreeMap<String, String>,
    pub duration_ms: u64,
    /// Rows returned (the first page for paged queries).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rows: Option<u64>,
    /// Rows changed by DML.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub affected: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// An export of every row: `csv → /path` (or `→ stdout`); `rows` is the count written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub export: Option<String>,
    /// Still executing: read from `history/running/` ([`Store::running`]), not stored.
    #[serde(skip)]
    pub running: bool,
}

impl Entry {
    /// `rows` / `affected` / the error, as one short text.
    pub fn outcome(&self) -> String {
        if let (Some(x), None, Some(n)) = (&self.export, &self.error, self.rows) {
            return format!("{n} row{} exported: {x}", if n == 1 { "" } else { "s" });
        }
        match (&self.error, self.affected, self.rows) {
            (Some(e), ..) => e.lines().next().unwrap_or("").to_string(),
            (None, Some(n), _) => format!("{n} affected"),
            (None, None, Some(n)) => format!("{n} row{}", if n == 1 { "" } else { "s" }),
            _ => "OK".into(),
        }
    }

    /// `14:03:22` today, `Nov 11 18:40` otherwise (local time).
    pub fn time_label(&self) -> String {
        use chrono::{DateTime, Local};
        let Ok(t) = DateTime::parse_from_rfc3339(&self.time) else { return self.time.clone() };
        let at = t.with_timezone(&Local);
        if at.date_naive() == Local::now().date_naive() { at.format("%H:%M:%S").to_string() } else { at.format("%b %d %H:%M").to_string() }
    }
}

pub struct Store {
    dir: PathBuf,
    /// Entries kept (`history.total`); older ones are deleted on record.
    pub total: usize,
}

// Both running and completed entries can contain sensitive SQL. Publish a complete
// owner-only file and never replace another process's entry.
fn save_entry(path: &Path, entry: &Entry) -> io::Result<()> {
    let mut tmp = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
    write_entry(&mut tmp, entry)?;
    tmp.persist_noclobber(path).map(|_| ()).map_err(|e| e.error)
}

fn write_entry(out: impl Write, entry: &Entry) -> io::Result<()> {
    let mut out = BufWriter::new(out);
    serde_json::to_writer_pretty(&mut out, entry)?;
    out.flush()
}

impl Store {
    /// `base` is `~/.siesta`.
    pub fn open(base: &Path) -> io::Result<Self> {
        let dir = base.join("history");
        std::fs::create_dir_all(&dir)?;
        Ok(Self { dir, total: 500 })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Saves `entry` (its `id`, `time` and `file` are filled in); returns the id.
    pub fn record(&self, file: &Path, mut entry: Entry) -> io::Result<String> {
        let now = chrono::Utc::now();
        // Nanoseconds keep ids (= file names) in execution order when sorted.
        let mut id = now.format("%Y-%m-%dT%H-%M-%S%.9fZ").to_string();
        entry.time = now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        entry.file = file.to_string_lossy().into_owned();
        loop {
            entry.id = id.clone();
            match save_entry(&self.dir.join(format!("{id}.json")), &entry) {
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => id.push('_'),
                result => break result?,
            }
        }
        // Prune by file name: no entry needs reading.
        for old in self.ids().into_iter().skip(self.total.max(1)) {
            std::fs::remove_file(self.dir.join(format!("{old}.json")))?;
        }
        Ok(id)
    }

    /// Mark a statement as executing: `history/running/<id>.json`, which other processes (the
    /// app's History) see. Dropping the guard removes it.
    pub fn begin(&self, file: &Path, mut entry: Entry) -> io::Result<Running> {
        let dir = self.dir.join("running");
        std::fs::create_dir_all(&dir)?;
        let now = chrono::Utc::now();
        entry.id = format!("{}-{}", now.format("%Y-%m-%dT%H-%M-%S%.9fZ"), std::process::id());
        entry.time = now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        entry.file = file.to_string_lossy().into_owned();
        let path = dir.join(format!("{}.json", entry.id));
        save_entry(&path, &entry)?;
        Ok(Running(path))
    }

    /// Statements executing now, newest first. A marker left by a killed process is dropped
    /// after [`STALE`].
    pub fn running(&self) -> Vec<Entry> {
        let mut out: Vec<Entry> = std::fs::read_dir(self.dir.join("running"))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|f| {
                if f.metadata().ok()?.modified().ok()?.elapsed().unwrap_or_default() > STALE {
                    let _ = std::fs::remove_file(f.path());
                    return None;
                }
                let e: Entry = serde_json::from_slice(&std::fs::read(f.path()).ok()?).ok()?;
                Some(Entry { running: true, ..e })
            })
            .collect();
        out.sort_unstable_by(|a, b| b.id.cmp(&a.id));
        out
    }

    /// Ids, newest first.
    fn ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = std::fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| e.file_name().to_str()?.strip_suffix(".json").map(str::to_string))
            .collect();
        ids.sort_unstable_by(|a, b| b.cmp(a));
        ids
    }

    /// Newest first.
    // ponytail: reads every entry (≤ `total` small files) when the window opens; add an index file if it shows up.
    pub fn list(&self) -> Vec<Entry> {
        self.ids().iter().filter_map(|id| serde_json::from_slice::<Entry>(&std::fs::read(self.dir.join(format!("{id}.json"))).ok()?).ok()).collect()
    }
}

/// A `running` marker older than this belongs to a killed process.
// ponytail: age instead of a PID liveness check; a statement slower than this vanishes from the list early.
const STALE: std::time::Duration = std::time::Duration::from_secs(600);

/// Executing marker from [`Store::begin`]; removed on drop (done, failed or interrupted).
pub struct Running(PathBuf);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_buffers_large_entries_and_propagates_flush_errors() {
        #[derive(Default)]
        struct Sink { bytes: Vec<u8>, writes: usize, fail: bool }
        impl Write for Sink {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.writes += 1;
                self.bytes.extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                if self.fail { Err(io::Error::other("flush failed")) } else { Ok(()) }
            }
        }
        let entry = Entry { sql: "SELECT 'some data';\n".repeat(10_000), ..Default::default() };
        let mut sink = Sink::default();
        write_entry(&mut sink, &entry).unwrap();
        assert_eq!(serde_json::from_slice::<Entry>(&sink.bytes).unwrap(), entry);
        assert!(sink.writes < 100, "{} writes", sink.writes);
        sink.fail = true;
        assert_eq!(write_entry(&mut sink, &entry).unwrap_err().to_string(), "flush failed");
    }

    #[test]
    fn one_history_record_list_prune() {
        let base = tempfile::tempdir().unwrap();
        let mut s = Store::open(base.path()).unwrap();
        assert_eq!(s.dir(), base.path().join("history"));
        s.total = 3;
        let (file, other) = (Path::new("/w1/q/reports.sql"), Path::new("/w2/x.sql"));
        for (sql, rows) in [("SELECT 1", 1), ("SELECT 2", 2)] {
            s.record(file, Entry { connection: "dev".into(), sql: sql.into(), rows: Some(rows), ..Default::default() }).unwrap();
        }
        s.record(other, Entry { connection: "dev".into(), sql: "SELECT b".into(), ..Default::default() }).unwrap();
        s.record(file, Entry { connection: "dev".into(), sql: "DELETE".into(), error: Some("42P01 no table\ndetail".into()), ..Default::default() }).unwrap();
        // Newest first, the oldest one pruned; files are absolute.
        let list = s.list();
        assert_eq!(list.iter().map(|e| (e.sql.as_str(), e.file.as_str())).collect::<Vec<_>>(), [("DELETE", "/w1/q/reports.sql"), ("SELECT b", "/w2/x.sql"), ("SELECT 2", "/w1/q/reports.sql")]);
        assert_eq!((list[0].outcome(), list[2].outcome()), ("42P01 no table".into(), "2 rows".into()));
        assert!(list[0].time.ends_with('Z') && !list[0].time_label().is_empty());

        // An executing marker is listed apart from the history and gone on drop.
        let running = s.begin(file, Entry { source: "mcp".into(), sql: "SELECT pg_sleep(5)".into(), ..Default::default() }).unwrap();
        let r = s.running();
        #[cfg(unix)]
        for path in [&running.0, &s.dir.join(format!("{}.json", list[0].id))] {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
            assert_eq!(save_entry(path, &Entry::default()).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        }
        assert_eq!((r.len(), r[0].sql.as_str(), r[0].running, r[0].file.as_str()), (1, "SELECT pg_sleep(5)", true, "/w1/q/reports.sql"));
        assert_eq!(s.list().len(), 3);
        drop(running);
        assert!(s.running().is_empty());
    }
}
