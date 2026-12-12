//! Import of a CSV file into an existing table, all or nothing. Postgres takes the rows through
//! `COPY … FROM STDIN`, MySQL / MariaDB and SQLite through `INSERT`s with bound values: a cell is
//! never put into SQL text, and the server converts it to the column's type.

use std::{
    io::Read as _,
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
};

use sqlx::AssertSqlSafe;

use crate::{Conn, DbError, Session, lite_stop, quote_ident, timed_out};

/// A table column and where its values come from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CsvColumn {
    /// Index of the CSV column.
    pub from: usize,
    pub name: String,
    /// An empty cell becomes NULL, in a NOT NULL column an empty text.
    pub nullable: bool,
    /// `BLOB`s and the like: `\x01ff`, as an export writes them, is read as bytes.
    pub binary: bool,
}

#[derive(Debug, Clone)]
pub struct CsvImport {
    pub schema: String,
    pub table: String,
    pub columns: Vec<CsvColumn>,
    /// The first line names the columns.
    pub header: bool,
    pub delimiter: u8,
}

/// The start of a file, to map its columns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CsvPreview {
    pub delimiter: u8,
    /// The first line.
    pub first: Vec<String>,
    /// The line after it.
    pub second: Option<Vec<String>>,
}

/// Rows per `INSERT`, values per `INSERT` (SQLite takes 32766 parameters, MySQL 65535) and bytes
/// sent at once (MySQL refuses a packet over `max_allowed_packet`).
const ROWS: usize = 500;
const VALUES: usize = 30_000;
const BYTES: usize = 1 << 20;

type Row = Vec<Option<String>>;

fn csv_error(e: csv::Error) -> DbError {
    let line = e.position().map(|p| p.line());
    let what = match e.kind() {
        csv::ErrorKind::Io(e) => return DbError::msg(format!("can't read the file: {e}")),
        csv::ErrorKind::Utf8 { .. } => "not UTF-8 text: save the file as \"CSV UTF-8\"".to_string(),
        csv::ErrorKind::UnequalLengths { expected_len, len, .. } => format!("{len} column{}, the lines before have {expected_len}", if *len == 1 { "" } else { "s" }),
        _ => e.to_string(),
    };
    DbError::msg(line.map_or(what.clone(), |l| format!("line {l} of the file: {what}")))
}

fn reader(file: &Path, header: bool, delimiter: u8) -> Result<csv::Reader<std::fs::File>, DbError> {
    csv::ReaderBuilder::new().has_headers(header).delimiter(delimiter).from_path(file).map_err(csv_error)
}

/// The most frequent of `,` `;` tab `|` in the first line, outside quotes.
fn detect(start: &[u8]) -> u8 {
    let mut counts = [(b',', 0), (b';', 0), (b'\t', 0), (b'|', 0)];
    let mut quoted = false;
    for &b in start {
        match b {
            b'"' => quoted = !quoted,
            b'\n' if !quoted => break,
            _ if !quoted => counts.iter_mut().filter(|c| c.0 == b).for_each(|c| c.1 += 1),
            _ => {}
        }
    }
    // The first of equals, so a single column reads as plain CSV.
    counts.iter().rev().max_by_key(|c| c.1).map_or(b',', |c| c.0)
}

/// Reads the first two lines. `delimiter`: the user's choice, else it is detected.
pub fn csv_preview(file: &Path, delimiter: Option<u8>) -> Result<CsvPreview, DbError> {
    let delimiter = match delimiter {
        Some(d) => d,
        None => {
            let mut start = Vec::new();
            std::fs::File::open(file).and_then(|f| f.take(64 * 1024).read_to_end(&mut start)).map_err(|e| DbError::msg(format!("can't read the file: {e}")))?;
            detect(&start)
        }
    };
    let mut r = reader(file, false, delimiter)?;
    let mut lines = r.records().map(|r| r.map(|r| r.iter().map(str::to_string).collect::<Vec<_>>()).map_err(csv_error));
    let first = lines.next().ok_or_else(|| DbError::msg("the file is empty"))??;
    Ok(CsvPreview { delimiter, first, second: lines.next().transpose()? })
}

/// The table column of each CSV column: by name (case, spaces and punctuation ignored) with a
/// header, else by position. No table column is taken twice.
pub fn csv_mapping(first: &[String], header: bool, columns: &[String]) -> Vec<Option<usize>> {
    let plain = |s: &str| s.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect::<String>();
    let mut taken = vec![false; columns.len()];
    first
        .iter()
        .enumerate()
        .map(|(i, name)| {
            let found = if header { columns.iter().enumerate().position(|(c, t)| !taken[c] && !plain(name).is_empty() && plain(t) == plain(name)) } else { (i < columns.len()).then_some(i) };
            if let Some(c) = found {
                taken[c] = true;
            }
            found
        })
        .collect()
}

/// `\x01ff` as bytes.
fn hex(s: &str) -> Option<Vec<u8>> {
    let h = s.strip_prefix("\\x").filter(|h| h.len() % 2 == 0 && h.is_ascii())?;
    (0..h.len()).step_by(2).map(|i| u8::from_str_radix(&h[i..i + 2], 16).ok()).collect()
}

/// One line of `COPY`'s text format.
fn copy_line(row: &Row, out: &mut Vec<u8>) {
    for (i, v) in row.iter().enumerate() {
        if i > 0 {
            out.push(b'\t');
        }
        let Some(v) = v else {
            out.extend(b"\\N");
            continue;
        };
        for b in v.bytes() {
            match b {
                b'\\' => out.extend(b"\\\\"),
                b'\t' => out.extend(b"\\t"),
                b'\n' => out.extend(b"\\n"),
                b'\r' => out.extend(b"\\r"),
                b => out.push(b),
            }
        }
    }
    out.push(b'\n');
}

/// `INSERT INTO t (a, b) VALUES (?, ?), …`
fn insert_sql(target: &str, columns: usize, rows: usize) -> String {
    let row = format!("({})", vec!["?"; columns].join(", "));
    format!("INSERT INTO {target} VALUES {}", vec![row; rows].join(", "))
}

/// `1`-based data row → its line in the file.
fn line_of(file: &Path, spec: &CsvImport, row: u64) -> Option<u64> {
    let mut r = reader(file, spec.header, spec.delimiter).ok()?;
    r.byte_records().nth(row.checked_sub(1)? as usize)?.ok()?.position().map(|p| p.line())
}

fn cancelled() -> DbError {
    DbError::msg("Cancelled")
}

impl Session {
    /// Puts every row of `file` into the table, or none. Without an open transaction it runs in its
    /// own, which manual commit leaves open; inside one a failure undoes only the import.
    /// `go` turning false stops it (with [`crate::CancelHandle`] for the statement in flight).
    /// Returns the rows imported and the server's warnings.
    pub async fn import_csv(&mut self, file: &Path, spec: &CsvImport, progress: &AtomicU64, go: &(dyn Fn() -> bool + Sync)) -> Result<(u64, Vec<String>), DbError> {
        if !self.dialect().is_sql() {
            return Err(DbError::msg("CSV import needs an SQL connection"));
        }
        if self.spec.read_only {
            return Err(DbError { message: "Read-only connection: an import is not allowed.".into(), refused: true, ..Default::default() });
        }
        if spec.columns.is_empty() {
            return Err(DbError::msg("no column is chosen"));
        }
        let db = |e| DbError::from_sqlx(e, 0, 0);
        let inside = self.in_transaction();
        if inside {
            self.simple("SAVEPOINT siesta_import").await.map_err(db)?;
        } else {
            self.begin().await?;
        }
        let mut result = self.import_rows(file, spec, progress, go).await;
        if result.is_ok() && !go() {
            result = Err(cancelled());
        }
        match result {
            Ok(done) => {
                if inside {
                    self.simple("RELEASE SAVEPOINT siesta_import").await.map_err(db)?;
                } else if !self.manual_commit {
                    let committed = self.simple("COMMIT").await.map_err(db);
                    if committed.is_err() {
                        let _ = self.simple("ROLLBACK").await;
                    }
                    self.in_tx = false;
                    committed?;
                }
                Ok(done)
            }
            Err(e) if e.connection_lost => {
                self.reopen().await?;
                Err(DbError { message: format!("The connection was lost, nothing was imported: {}", e.message), ..e })
            }
            Err(mut e) => {
                if inside {
                    let _ = self.simple("ROLLBACK TO SAVEPOINT siesta_import").await;
                } else {
                    let _ = self.simple("ROLLBACK").await;
                    self.in_tx = false;
                }
                if timed_out(&e) {
                    e.message += " (raise the connection's statement timeout)";
                }
                Err(e)
            }
        }
    }

    async fn import_rows(&mut self, file: &Path, spec: &CsvImport, progress: &AtomicU64, go: &(dyn Fn() -> bool + Sync)) -> Result<(u64, Vec<String>), DbError> {
        let d = self.dialect();
        let names: Vec<String> = spec.columns.iter().map(|c| quote_ident(d, &c.name)).collect();
        let target = format!("{}.{} ({})", quote_ident(d, &spec.schema), quote_ident(d, &spec.table), names.join(", "));
        let mut csv = reader(file, spec.header, spec.delimiter)?;
        let mut rows = csv.records().map(|r| -> Result<Row, DbError> {
            let r = r.map_err(csv_error)?;
            Ok(spec.columns.iter().map(|c| r.get(c.from).filter(|v| !v.is_empty() || !c.nullable).map(str::to_string)).collect())
        });
        if let Conn::Pg(c) = &mut self.conn {
            let e = |e: sqlx::Error| {
                // `COPY t, line 3, column age: "x"`: the line counts the rows sent.
                let place = match &e {
                    sqlx::Error::Database(d) => d.try_downcast_ref::<sqlx::postgres::PgDatabaseError>().and_then(|d| d.r#where()).map(str::to_string),
                    _ => None,
                };
                let mut out = DbError::from_sqlx(e, 0, 0);
                let after = place.as_deref().and_then(|p| p.split_once(", line ")).map(|(_, p)| p);
                let row = after.and_then(|p| p.split(|c: char| !c.is_ascii_digit()).next()).and_then(|n| n.parse().ok());
                if let Some(line) = row.and_then(|r| line_of(file, spec, r)) {
                    let column = after.and_then(|p| p.split_once(", column ")).map(|(_, c)| format!(", column {}", c.split(':').next().unwrap_or(c))).unwrap_or_default();
                    out.message = format!("line {line} of the file{column}: {}", out.message);
                }
                out
            };
            let mut copy = c.copy_in_raw(&format!("COPY {target} FROM STDIN")).await.map_err(e)?;
            let (mut buf, mut n) = (Vec::with_capacity(BYTES), 0);
            loop {
                let row = rows.next().transpose();
                let stop = match &row {
                    Err(e) => Some(e.clone()),
                    Ok(_) if !go() => Some(cancelled()),
                    Ok(_) => None,
                };
                if let Some(e) = stop {
                    let _ = copy.abort("stopped").await;
                    return Err(e);
                }
                let last = match row? {
                    Some(row) => {
                        copy_line(&row, &mut buf);
                        n += 1;
                        false
                    }
                    None => true,
                };
                if buf.len() >= BYTES || (last && !buf.is_empty()) {
                    copy.send(std::mem::take(&mut buf)).await.map_err(e)?;
                    progress.store(n, Ordering::Relaxed);
                }
                if last {
                    break;
                }
            }
            return Ok((copy.finish().await.map_err(e)?, vec![]));
        }
        let (mut done, mut warnings) = (0u64, vec![]);
        let per = ROWS.min(VALUES / spec.columns.len()).max(1);
        let mut end = false;
        while !end {
            let (mut batch, mut bytes) = (Vec::<Row>::new(), 0);
            while batch.len() < per && bytes < BYTES {
                let Some(row) = rows.next().transpose()? else {
                    end = true;
                    break;
                };
                bytes += row.iter().flatten().map(String::len).sum::<usize>();
                batch.push(row);
            }
            if batch.is_empty() {
                break;
            }
            if !go() {
                return Err(cancelled());
            }
            if let Err(e) = self.insert(&target, spec, &batch).await {
                // Which row it was: one by one up to the same error. Everything is undone anyway.
                if !e.connection_lost && !timed_out(&e) {
                    for (i, row) in batch.iter().enumerate() {
                        if !go() {
                            return Err(cancelled());
                        }
                        if let Err(mut e) = self.insert(&target, spec, std::slice::from_ref(row)).await {
                            if let Some(line) = line_of(file, spec, done + i as u64 + 1) {
                                e.message = format!("line {line} of the file: {}", e.message);
                            }
                            return Err(e);
                        }
                    }
                }
                return Err(e);
            }
            if warnings.len() < 5 {
                warnings.extend(self.mysql_warnings().await);
                warnings.truncate(5);
            }
            done += batch.len() as u64;
            progress.store(done, Ordering::Relaxed);
        }
        Ok((done, warnings))
    }

    async fn insert(&mut self, target: &str, spec: &CsvImport, rows: &[Row]) -> Result<(), DbError> {
        let sql = insert_sql(target, spec.columns.len(), rows.len());
        let timeout = self.timeout_ms.filter(|&ms| ms > 0).map(std::time::Duration::from_millis);
        // Two databases, two argument types: the same loop.
        macro_rules! bound {
            () => {{
                // A full batch repeats, its statement is worth keeping; the last one is not.
                let mut q = sqlx::query(AssertSqlSafe(sql.clone())).persistent(rows.len() > 1 && rows.len() == ROWS);
                for row in rows {
                    for (c, v) in spec.columns.iter().zip(row) {
                        q = match v.as_deref().filter(|_| c.binary).and_then(hex) {
                            Some(b) => q.bind(b),
                            None => q.bind(v.clone()),
                        };
                    }
                }
                q
            }};
        }
        let r = match &mut self.conn {
            Conn::My(c) => bound!().execute(&mut *c).await.map(drop),
            Conn::Lite(c) => {
                let stop = lite_stop(&self.opts);
                stop.arm(timeout);
                let r = bound!().execute(&mut *c).await.map(drop);
                stop.disarm();
                r
            }
            _ => Ok(()),
        };
        r.map_err(|e| self.explain(DbError::from_sqlx(e, 0, 0)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn delimiters_and_previews() {
        assert_eq!(detect(b"a,b;c,d\n;;;;"), b',');
        assert_eq!(detect(b"\"a,b,c\";d\n"), b';');
        assert_eq!(detect(b"a\tb"), b'\t');
        assert_eq!(detect(b"one"), b',');
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("a.csv");
        // A byte order mark (Excel) is not part of the first name.
        std::fs::write(&f, "\u{feff}id;name\r\n1;\"a;\nb\"\r\n").unwrap();
        assert_eq!(csv_preview(&f, None).unwrap(), CsvPreview { delimiter: b';', first: strings(&["id", "name"]), second: Some(strings(&["1", "a;\nb"])) });
        std::fs::write(&f, "").unwrap();
        assert!(csv_preview(&f, None).unwrap_err().message.contains("empty"));
        std::fs::write(&f, b"a,b\n1,\xff\n").unwrap();
        assert!(csv_preview(&f, None).unwrap_err().message.contains("UTF-8"));
        std::fs::write(&f, "a,b\n1\n").unwrap();
        assert_eq!(csv_preview(&f, None).unwrap_err().message, "line 2 of the file: 1 column, the lines before have 2");
    }

    #[test]
    fn mapping_by_name_or_place() {
        let cols = strings(&["id", "user_name", "note"]);
        assert_eq!(csv_mapping(&strings(&["User Name", "other", "ID", "id"]), true, &cols), [Some(1), None, Some(0), None]);
        assert_eq!(csv_mapping(&strings(&["1", "x", "y", "z"]), false, &cols), [Some(0), Some(1), Some(2), None]);
    }

    #[test]
    fn rows_as_copy_and_insert() {
        let mut out = vec![];
        copy_line(&vec![Some("a\tb\\\nc".into()), None, Some("\\N".into()), Some("".into())], &mut out);
        assert_eq!(String::from_utf8(out).unwrap(), "a\\tb\\\\\\nc\t\\N\t\\\\N\t\n");
        assert_eq!(insert_sql("t (a, b)", 2, 2), "INSERT INTO t (a, b) VALUES (?, ?), (?, ?)");
        assert_eq!(hex("\\x01fF"), Some(vec![1, 255]));
        assert_eq!((hex("01ff"), hex("\\x1"), hex("\\xzz")), (None, None, None));
    }
}
