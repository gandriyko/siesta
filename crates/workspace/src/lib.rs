//! GUI-free workspace pieces, as in Respite: what the sidebar lists — the central folder
//! (`~/.config/siesta/collections`, with subfolders; files from elsewhere are copied in, never
//! referenced) — and the UI state that survives a restart (`~/.siesta/state.json`: open files, cursors).
//!
//! Change watching is not here: the app polls mtimes (as Respite does), which needs no extra crate.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// A query file Siesta lists and runs: `.sql`, an Elasticsearch `.es` file or a MongoDB
/// `.mongodb.js` file.
pub fn is_sql(p: &Path) -> bool {
    p.extension().is_some_and(|e| e.eq_ignore_ascii_case("sql")) || own_dialect(p).is_some()
}

/// [`is_sql`] that a symlink can't fake: the file it leads to is a query file too.
pub fn is_query_file(p: &Path) -> bool {
    is_sql(p) && std::fs::canonicalize(p).map_or(true, |target| is_sql(&target))
}

/// An Elasticsearch requests file (Kibana console format).
pub fn is_es(p: &Path) -> bool {
    p.extension().is_some_and(|e| e.eq_ignore_ascii_case("es"))
}

/// A MongoDB file in mongosh syntax.
pub fn is_mongo(p: &Path) -> bool {
    p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.to_ascii_lowercase().ends_with(".mongodb.js"))
}

/// The dialect a file has whatever its connection: `.es` and `.mongodb.js`; `None` for `.sql`.
fn own_dialect(p: &Path) -> Option<sql_split::Dialect> {
    if is_es(p) {
        Some(sql_split::Dialect::Elastic)
    } else if is_mongo(p) {
        Some(sql_split::Dialect::Mongo)
    } else {
        None
    }
}

/// The dialect a file is split with before its connection is known: `.es` is always Elastic,
/// `.mongodb.js` always Mongo, `.sql` is Postgres until the connection says MySQL.
pub fn file_dialect(p: &Path) -> sql_split::Dialect {
    own_dialect(p).unwrap_or_default()
}

/// Why a file can't run on a connection of dialect `conn`: `.es` needs Elasticsearch,
/// `.mongodb.js` MongoDB, `.sql` an SQL server.
pub fn mismatch(p: &Path, conn: sql_split::Dialect) -> Option<&'static str> {
    use sql_split::Dialect::{Elastic, Mongo};
    let server = (!conn.is_sql()).then_some(conn);
    match (own_dialect(p), server) {
        (a, b) if a == b => None,
        (Some(Elastic), _) => Some(".es files run on Elasticsearch connections"),
        (Some(Mongo), _) => Some(".mongodb.js files run on MongoDB connections"),
        (_, Some(Elastic)) => Some("Elasticsearch connections run .es files"),
        _ => Some("MongoDB connections run .mongodb.js files"),
    }
}

/// Folders and `.sql` files under the central folder `root` (`~/.config/siesta/collections`),
/// sorted. Folders are listed so that an empty new one shows up. Respects `.gitignore` and skips
/// hidden entries.
pub fn scan(root: &Path) -> Vec<PathBuf> {
    // ponytail: depth cap guards against a runaway tree; raise if real collections nest deeper.
    let mut found: Vec<PathBuf> = ignore::WalkBuilder::new(root)
        .max_depth(Some(8))
        .build()
        .flatten()
        .map(|e| e.into_path())
        .filter(|p| p != root && (p.is_dir() || (p.is_file() && is_sql(p))))
        .collect();
    found.sort();
    found
}

/// The query file of the central folder `collections` where one of `statements` is marked
/// `-- @confirm`, and which of them (by [`sql_split::fingerprint`], read as `dialect`).
pub fn marked_confirm(collections: &Path, statements: &[&str], dialect: sql_split::Dialect) -> Option<(usize, PathBuf)> {
    let wanted: Vec<String> = statements.iter().map(|s| sql_split::fingerprint(s, dialect)).collect();
    scan(collections).into_iter().filter(|p| p.is_file() && mismatch(p, dialect).is_none()).find_map(|p| {
        let src = std::fs::read_to_string(&p).ok().filter(|s| s.contains("@confirm"))?;
        let file = sql_split::split(&src, dialect);
        let i = file.statements.iter().filter(|s| s.confirm).find_map(|s| {
            let marked = sql_split::fingerprint(s.text(&src), dialect);
            wanted.iter().position(|w| *w == marked)
        })?;
        Some((i, p))
    })
}

/// Rewrites `-- @connection old` to the new name (`renames`: `(old, new)` pairs) on disk in every
/// query file of the central folder `collections`. Returns how many files were changed and the
/// errors of those that could not be written.
pub fn rewrite_connection_refs(collections: &Path, renames: &[(String, String)]) -> (usize, Vec<String>) {
    let files: Vec<PathBuf> = scan(collections).into_iter().filter(|p| p.is_file()).collect();
    let (mut changed, mut errors) = (0, Vec::new());
    for f in files.iter().filter(|f| is_sql(f)) {
        let Ok(text) = std::fs::read_to_string(f) else { continue };
        let d = file_dialect(f);
        let Some(old) = sql_split::split(&text, d).connection else { continue };
        let Some((_, new)) = renames.iter().find(|(o, _)| *o == old) else { continue };
        let Some(rewritten) = sql_split::rewrite_connection(&text, d, Some(new)) else { continue };
        match std::fs::write(f, rewritten) {
            Ok(()) => changed += 1,
            Err(e) => errors.push(format!("{}: {e}", f.display())),
        }
    }
    (changed, errors)
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct OpenFile {
    pub path: PathBuf,
    /// 0-based cursor line and column.
    pub line: u32,
    pub column: u32,
}

/// What is restored on the next launch. The connection and database of a file are not here:
/// they are its own `-- @connection` / `-- @database` lines (as Respite's `# @env`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkspaceState {
    /// Tabs, left to right.
    pub open: Vec<OpenFile>,
    /// The tab that was in front.
    pub current: Option<PathBuf>,
    /// Pinned and hidden result columns, the last changed at the end.
    pub columns: Vec<ResultColumns>,
}

/// The columns picked for one result of a file.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ResultColumns {
    pub path: PathBuf,
    /// The result's column names; for documents the statement.
    pub result: Vec<String>,
    /// A name and its number among equal names.
    pub pinned: Vec<(String, usize)>,
    pub hidden: Vec<(String, usize)>,
}

/// The saved state; missing or unreadable (or an older layout) is the empty one.
pub fn load_state(base: &Path) -> WorkspaceState {
    std::fs::read(base.join("state.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

pub fn save_state(base: &Path, state: &WorkspaceState) {
    write(base, "state.json", &serde_json::to_vec(state).unwrap_or_default());
}

/// Written through a temp file, so a crash never leaves half a file.
fn write(base: &Path, name: &str, bytes: &[u8]) {
    let write = std::fs::create_dir_all(base).and_then(|()| {
        let tmp = base.join(format!("{name}.tmp"));
        std::fs::write(&tmp, bytes)?;
        std::fs::rename(tmp, base.join(name))
    });
    if let Err(e) = write {
        eprintln!("siesta: {name} not saved: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_lists_folders_and_sql() {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        for d in ["api/v2", "empty", ".hidden"] {
            std::fs::create_dir_all(r.join(d)).unwrap();
        }
        for f in ["a.sql", "api/v2/b.SQL", "api/notes.txt", ".hidden/e.sql"] {
            std::fs::write(r.join(f), "").unwrap();
        }
        let rel: Vec<String> = scan(r).iter().map(|p| p.strip_prefix(r).unwrap().to_string_lossy().into_owned()).collect();
        assert_eq!(rel, ["a.sql", "api", "api/v2", "api/v2/b.SQL", "empty"]);
    }

    #[test]
    fn state_round_trip() {
        let (base, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let a = other.path().join("a.sql");
        assert_eq!(load_state(base.path()), WorkspaceState::default());
        let st = WorkspaceState { open: vec![OpenFile { path: a.clone(), line: 3, column: 1 }], current: Some(a.clone()), columns: vec![ResultColumns { path: a.clone(), result: vec!["id".into()], pinned: vec![("id".into(), 0)], hidden: vec![] }] };
        save_state(base.path(), &st);
        assert_eq!(load_state(base.path()), st);
        // A state.json of the old per-workspace layout reads as empty, not as an error.
        std::fs::write(base.path().join("state.json"), r#"{"workspaces": {}, "last": "/x", "recent": []}"#).unwrap();
        assert_eq!(load_state(base.path()), WorkspaceState::default());
    }

    #[test]
    fn rewrites_connection_refs_in_central_files() {
        let dir = tempfile::tempdir().unwrap();
        let coll = dir.path().join("collections");
        std::fs::create_dir_all(coll.join("sub")).unwrap();
        let (a, b, c) = (coll.join("a.sql"), coll.join("sub/b.sql"), coll.join("c.sql"));
        std::fs::write(&a, "-- @connection My DB\nselect 1;\n").unwrap();
        std::fs::write(&b, "-- @connection My DB\nselect 2;\n").unwrap();
        std::fs::write(&c, "-- @connection fine\nselect 3;\n").unwrap();
        let (n, errs) = rewrite_connection_refs(&coll, &[("My DB".into(), "my-db".into())]);
        assert_eq!((n, errs.len()), (2, 0));
        assert!(std::fs::read_to_string(&a).unwrap().starts_with("-- @connection my-db\n"));
        assert!(std::fs::read_to_string(&b).unwrap().starts_with("-- @connection my-db\n"));
        assert!(std::fs::read_to_string(&c).unwrap().starts_with("-- @connection fine\n"));
    }
}
