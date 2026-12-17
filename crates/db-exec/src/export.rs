//! Export of a whole result: writers for CSV / JSON / JSON Lines that take one row at a time, and
//! the file they are published through. Shared by `siesta export`, the MCP tool and the app.

use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};

use crate::{Column, DbError, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportFormat {
    Csv,
    Json,
    Jsonl,
}

impl ExportFormat {
    /// Also the file extension.
    pub fn name(self) -> &'static str {
        match self {
            ExportFormat::Csv => "csv",
            ExportFormat::Json => "json",
            ExportFormat::Jsonl => "jsonl",
        }
    }

    /// By a file name's extension, case ignored.
    pub fn of(path: &Path) -> Option<ExportFormat> {
        let ext = path.extension()?.to_str()?.to_ascii_lowercase();
        [ExportFormat::Csv, ExportFormat::Json, ExportFormat::Jsonl].into_iter().find(|f| f.name() == ext)
    }
}

#[derive(Debug)]
pub enum ExportError {
    Db(DbError),
    /// The output could not be written (disk full, closed pipe, size limit).
    Write(io::Error),
}

impl std::fmt::Display for ExportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ExportError::Db(e) => e.fmt(f),
            ExportError::Write(e) => write!(f, "can't write the export: {e}"),
        }
    }
}

impl From<DbError> for ExportError {
    fn from(e: DbError) -> Self {
        ExportError::Db(e)
    }
}

impl From<io::Error> for ExportError {
    fn from(e: io::Error) -> Self {
        ExportError::Write(e)
    }
}

/// Rows in, text out. Call [`columns`](Self::columns) once (documents need none), then
/// [`row`](Self::row) or [`document`](Self::document), then [`finish`](Self::finish).
pub struct Writer<W: Write> {
    out: W,
    format: ExportFormat,
    names: Vec<String>,
    labels: sql_split::MysqlLabels,
    rows: u64,
}

impl<W: Write> Writer<W> {
    pub fn new(out: W, format: ExportFormat) -> Self {
        Writer { out, format, names: Vec::new(), rows: 0, labels: Default::default() }
    }

    pub fn with_mysql_labels(mut self, labels: sql_split::MysqlLabels) -> Self {
        self.labels = labels;
        self
    }

    pub fn format(&self) -> ExportFormat {
        self.format
    }

    pub fn rows(&self) -> u64 {
        self.rows
    }

    /// The header. A repeated name gets `_2`, `_3` in JSON, where keys must differ.
    pub fn columns(&mut self, columns: &[Column]) -> io::Result<()> {
        let names = columns.iter().enumerate().map(|(i, c)| self.labels.name(i, &c.name));
        if self.format == ExportFormat::Csv {
            self.names = names.map(str::to_owned).collect();
            if !self.names.is_empty() {
                let line: Vec<String> = self.names.iter().map(|n| csv_field(n)).collect();
                self.out.write_all(line.join(",").as_bytes())?;
                self.out.write_all(b"\r\n")?;
            }
            return Ok(());
        }
        let mut taken = HashSet::new();
        self.names = names
            .map(|base| {
                let mut name = base.to_owned();
                let mut n = 1;
                while !taken.insert(name.clone()) {
                    n += 1;
                    name = format!("{base}_{n}");
                }
                name
            })
            .collect();
        Ok(())
    }

    pub fn row(&mut self, row: &[Value]) -> io::Result<()> {
        if self.format == ExportFormat::Csv {
            let line: Vec<String> = row.iter().map(|v| if *v == Value::Null { String::new() } else { csv_field(&v.display()) }).collect();
            self.out.write_all(line.join(",").as_bytes())?;
            self.out.write_all(b"\r\n")?;
            self.rows += 1;
            return Ok(());
        }
        let object: serde_json::Map<String, serde_json::Value> = self.names.iter().cloned().zip(row.iter().map(Value::to_json)).collect();
        self.document(&serde_json::Value::Object(object))
    }

    /// One JSON value (a MongoDB document): JSON and JSON Lines only.
    pub fn document(&mut self, doc: &serde_json::Value) -> io::Result<()> {
        match self.format {
            ExportFormat::Csv => return Err(io::Error::other("documents have no fixed columns: export them as JSON or JSON Lines")),
            ExportFormat::Json => self.out.write_all(if self.rows == 0 { b"[\n" } else { b",\n" })?,
            ExportFormat::Jsonl => {}
        }
        serde_json::to_writer(&mut self.out, doc)?;
        if self.format == ExportFormat::Jsonl {
            self.out.write_all(b"\n")?;
        }
        self.rows += 1;
        Ok(())
    }

    /// Closes the JSON array and flushes. Returns the output and the row count.
    pub fn finish(mut self) -> io::Result<(W, u64)> {
        if self.format == ExportFormat::Json {
            self.out.write_all(if self.rows == 0 { b"[]\n" } else { b"\n]\n" })?;
        }
        self.out.flush()?;
        Ok((self.out, self.rows))
    }
}

/// RFC 4180: fields with `,` `"` or a line break are quoted.
pub fn csv_field(s: &str) -> String {
    if s.contains([',', '"', '\n', '\r']) { format!("\"{}\"", s.replace('"', "\"\"")) } else { s.to_string() }
}

/// A file that appears under its name only when complete: written to `.<name>.<unique>.part` next
/// to it (created exclusively), published by [`publish`](Self::publish), removed on drop.
pub struct PartFile {
    part: PathBuf,
    target: PathBuf,
    out: Option<BufWriter<File>>,
    /// Bytes still allowed.
    left: u64,
}

impl PartFile {
    pub fn create(target: &Path, max_bytes: u64) -> io::Result<PartFile> {
        let name = target.file_name().ok_or_else(|| io::Error::other("no file name"))?.to_string_lossy();
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
        // Short enough for a name already near the file system's limit.
        let stem: String = name.chars().take(40).collect();
        let part = target.with_file_name(format!(".{stem}.{}-{nanos:x}.part", std::process::id()));
        let mut opts = OpenOptions::new();
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
        let file = opts.write(true).create_new(true).open(&part)?;
        Ok(PartFile { part, target: target.to_path_buf(), out: Some(BufWriter::new(file)), left: max_bytes })
    }

    /// The temporary file being written.
    pub fn path(&self) -> &Path {
        &self.part
    }

    /// Moves the finished file to its name. Without `overwrite` an existing file (or link) there
    /// is an `AlreadyExists` error, decided atomically by the file system.
    pub fn publish(mut self, overwrite: bool) -> io::Result<()> {
        if let Some(mut out) = self.out.take() {
            out.flush()?;
            out.get_ref().sync_all()?;
        }
        if overwrite {
            std::fs::rename(&self.part, &self.target)
        } else {
            // `link` never replaces; `rename` would. The part file goes on drop.
            std::fs::hard_link(&self.part, &self.target)
        }
    }
}

impl Write for PartFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.len() as u64 > self.left {
            return Err(io::Error::other("the export is larger than the size limit"));
        }
        let out = self.out.as_mut().ok_or_else(|| io::Error::other("already published"))?;
        let n = out.write(buf)?;
        self.left -= n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.out.as_mut().map_or(Ok(()), Write::flush)
    }
}

impl Drop for PartFile {
    fn drop(&mut self) {
        self.out = None;
        let _ = std::fs::remove_file(&self.part);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cols(names: &[&str]) -> Vec<Column> {
        names.iter().map(|n| Column { name: (*n).into(), type_name: "text".into() }).collect()
    }

    fn write(format: ExportFormat, names: &[&str], rows: &[Vec<Value>]) -> String {
        let mut w = Writer::new(Vec::new(), format);
        w.columns(&cols(names)).unwrap();
        for r in rows {
            w.row(r).unwrap();
        }
        let (out, n) = w.finish().unwrap();
        assert_eq!(n, rows.len() as u64);
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn formats() {
        let rows = vec![
            vec![Value::Text("a,\"b\"\nc".into()), Value::Null, Value::Json(serde_json::json!({"k": [1]}))],
            vec![Value::Text("".into()), Value::Int(2), Value::Bytes(vec![1, 255])],
        ];
        assert_eq!(write(ExportFormat::Csv, &["x", "x", "y,z"], &rows), "x,x,\"y,z\"\r\n\"a,\"\"b\"\"\nc\",,\"{\"\"k\"\":[1]}\"\r\n,2,\\x01ff\r\n");
        let json: serde_json::Value = serde_json::from_str(&write(ExportFormat::Json, &["x", "x", "y"], &rows)).unwrap();
        assert_eq!(json, serde_json::json!([{"x": "a,\"b\"\nc", "x_2": null, "y": {"k": [1]}}, {"x": "", "x_2": 2, "y": "01ff"}]));
        let lines = write(ExportFormat::Jsonl, &["a", "b", "c"], &rows);
        assert_eq!(lines.lines().count(), 2);
        assert_eq!(write(ExportFormat::Csv, &["a"], &[]), "a\r\n");
        assert_eq!(write(ExportFormat::Json, &["a"], &[]), "[]\n");
        assert_eq!(write(ExportFormat::Jsonl, &["a"], &[]), "");
        assert!(Writer::new(Vec::new(), ExportFormat::Csv).document(&serde_json::json!({})).is_err());
        assert_eq!(ExportFormat::of(Path::new("a/B.CSV")), Some(ExportFormat::Csv));
        assert_eq!(ExportFormat::of(Path::new("a.sh")), None);
    }

    #[test]
    fn part_files_publish_whole_or_not_at_all() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("r.csv");
        let names = || std::fs::read_dir(dir.path()).unwrap().count();
        // Dropped: nothing is left.
        let mut p = PartFile::create(&target, 100).unwrap();
        p.write_all(b"half").unwrap();
        drop(p);
        assert_eq!(names(), 0);
        let mut p = PartFile::create(&target, 100).unwrap();
        p.write_all(b"one").unwrap();
        p.publish(false).unwrap();
        #[cfg(unix)]
        assert_eq!(std::os::unix::fs::PermissionsExt::mode(&target.metadata().unwrap().permissions()) & 0o777, 0o600);
        assert_eq!((std::fs::read_to_string(&target).unwrap().as_str(), names()), ("one", 1));
        // Without overwrite neither a file nor a link (dangling or not) is replaced.
        let mut p = PartFile::create(&target, 100).unwrap();
        p.write_all(b"two").unwrap();
        assert_eq!(p.publish(false).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        let link = dir.path().join("link.csv");
        std::os::unix::fs::symlink(dir.path().join("elsewhere"), &link).unwrap();
        assert_eq!(PartFile::create(&link, 100).unwrap().publish(false).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        assert!(!dir.path().join("elsewhere").exists());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "one");
        let mut p = PartFile::create(&target, 100).unwrap();
        p.write_all(b"two").unwrap();
        p.publish(true).unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "two");
        let mut p = PartFile::create(&dir.path().join("big.csv"), 3).unwrap();
        assert!(p.write_all(b"four").unwrap_err().to_string().contains("size limit"));
    }
}
