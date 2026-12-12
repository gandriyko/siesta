//! SQLite runs in-process on a temp file: no server needed.

use std::sync::atomic::AtomicU64;
use std::time::{Duration, Instant};

use db_conn::{Connection, Driver, Ssl};
use db_exec::{ExportFormat, Page, Session, Value, Writer};
use sql_split::{Dialect, Kind};

fn conn(path: &std::path::Path) -> Connection {
    Connection {
        name: "lite".into(),
        driver: Driver::Sqlite,
        url: None,
        host: None,
        socket: None,
        port: None,
        ssh: None,
        database: Some(path.display().to_string()),
        user: None,
        password: None,
        password_enc: None,
        ssl: Ssl::default(),
        read_only: false,
        protected: false,
        schema: None,
        init_sql: None,
        color: None,
        statement_timeout_ms: None, manual_commit: false,
    }
}

/// A database file with `t` (id, name, score, data, flag) and three rows.
async fn fixture() -> (tempfile::TempDir, Connection) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("app.db");
    std::fs::File::create(&path).unwrap();
    let c = conn(&path);
    let mut s = Session::open(&c).await.unwrap();
    let setup = "CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT NOT NULL, score REAL, data BLOB, flag BOOLEAN);\
                 CREATE INDEX t_name ON t (name);\
                 INSERT INTO t VALUES (1, 'ann', 1.5, x'00ff', 1), (2, 'bob', NULL, NULL, 0), (3, 'cy', 3, NULL, NULL);\
                 CREATE VIEW v AS SELECT id, name FROM t";
    s.run(setup, Kind::Other, &Page::default()).await.unwrap();
    s.close().await;
    (dir, c)
}

fn run_kind(sql: &str) -> Kind {
    sql_split::split(sql, Dialect::Sqlite).statements[0].kind
}

#[tokio::test]
async fn values_pages_and_filters() {
    let (_dir, c) = fixture().await;
    let mut s = Session::open(&c).await.unwrap();
    let sql = "SELECT id, name, score, data, flag, id * 2 AS twice FROM t ORDER BY id";
    let o = s.run(sql, run_kind(sql), &Page::default()).await.unwrap();
    let types: Vec<&str> = o.columns.iter().map(|c| c.type_name.as_str()).collect();
    assert_eq!(types, ["INTEGER", "TEXT", "REAL", "BLOB", "BOOLEAN", "INTEGER"]);
    assert_eq!(o.rows[0], vec![Value::Int(1), Value::Text("ann".into()), Value::Float(1.5), Value::Bytes(vec![0, 255]), Value::Bool(true), Value::Int(2)]);
    assert_eq!(o.rows[1][2], Value::Null);
    assert!(o.wrapped && !o.has_more);
    // The page's LIMIT is appended to a plain statement, so its ORDER BY holds.
    assert!(o.executed_sql.ends_with("LIMIT 101 OFFSET 0"), "{}", o.executed_sql);

    let page = Page { size: 1, offset: 1, sort: vec![("name".into(), true)], filters: vec![("id".into(), ">=2".into())] };
    let o = s.run(sql, Kind::Query, &page).await.unwrap();
    assert_eq!((o.rows.len(), o.has_more, &o.rows[0][1]), (1, false, &Value::Text("bob".into())));
    // A number typed in a filter matches an expression column too.
    let page = Page { filters: vec![("twice".into(), "=4".into()), ("name".into(), "O".into())], ..Page::default() };
    let o = s.run(sql, Kind::Query, &page).await.unwrap();
    assert_eq!(o.rows.len(), 1);
    assert_eq!(s.count(sql, &[("score".into(), "!null".into())]).await.unwrap(), 2);

    let o = s.run("UPDATE t SET score = 0 WHERE id > 1", Kind::Other, &Page::default()).await.unwrap();
    assert_eq!(o.rows_affected, Some(2));
    let o = s.run("PRAGMA table_info(t)", run_kind("PRAGMA table_info(t)"), &Page::default()).await.unwrap();
    assert_eq!(o.rows.len(), 5);
    s.close().await;
}

#[tokio::test]
async fn schema_ddl_and_sources() {
    let (_dir, c) = fixture().await;
    let mut s = Session::open(&c).await.unwrap();
    assert!(s.databases().await.unwrap().is_empty());
    assert!(db_exec::list_databases(&c, Duration::from_secs(5)).await.unwrap().is_empty());
    let schema = s.schema().await.unwrap();
    assert_eq!(schema.schemas.len(), 1);
    assert_eq!(schema.schemas[0].name, "main");
    let (_, t) = schema.find("t").unwrap();
    let cols: Vec<(&str, &str, bool, bool)> = t.columns.iter().map(|c| (c.name.as_str(), c.data_type.as_str(), c.nullable, c.primary_key)).collect();
    assert_eq!(cols[0], ("id", "INTEGER", false, true));
    assert_eq!(cols[1], ("name", "TEXT", false, false));
    assert_eq!(cols[2], ("score", "REAL", true, false));
    assert_eq!(t.indexes.iter().map(|i| (i.name.as_str(), i.columns.clone())).collect::<Vec<_>>(), [("t_name", vec!["name".to_string()])]);
    assert_eq!(schema.find("v").unwrap().1.kind, db_exec::TableKind::View);
    let ddl = s.table_ddl("main", "t").await.unwrap();
    assert!(ddl.starts_with("CREATE TABLE t (") && ddl.contains("\nCREATE INDEX t_name ON t (name);"), "{ddl}");
    assert!(s.table_ddl("main", "nope").await.is_err());

    let src = s.source("SELECT name, id, upper(name) FROM t").await.unwrap();
    assert_eq!(src.tables.len(), 1);
    assert_eq!((src.tables[0].schema.as_str(), src.tables[0].name.as_str(), src.tables[0].primary_key.clone()), ("main", "t", vec!["id".to_string()]));
    assert_eq!(src.columns, vec![Some((0, "name".into())), Some((0, "id".into())), None]);
    s.close().await;
}

#[tokio::test]
async fn read_only_file_refuses_writes() {
    let (_dir, mut c) = fixture().await;
    c.read_only = true;
    let mut s = Session::open(&c).await.unwrap();
    assert_eq!(s.run("SELECT count(*) FROM t", Kind::Query, &Page::default()).await.unwrap().rows[0][0], Value::Int(3));
    // Siesta's own check, then SQLite's (a statement the check lets through still can't write).
    assert!(s.run("DELETE FROM t", Kind::Other, &Page::default()).await.unwrap_err().refused);
    let e = s.run("SELECT 1; CREATE TEMP TABLE x (a)", Kind::Read, &Page::default()).await;
    assert!(e.is_err());
    s.close().await;
}

#[tokio::test]
async fn timeout_and_cancel_stop_a_statement() {
    let (_dir, c) = fixture().await;
    let mut s = Session::open(&c).await.unwrap();
    let slow = "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n) SELECT count(*) FROM n";
    s.set_statement_timeout(Some(200)).await.unwrap();
    let started = Instant::now();
    let e = s.run(slow, Kind::Query, &Page::default()).await.unwrap_err();
    assert!(e.message.contains("statement timeout"), "{e}");
    assert!(started.elapsed() < Duration::from_secs(5));
    // The next statement runs with a fresh deadline.
    assert_eq!(s.run("SELECT 1", Kind::Query, &Page::default()).await.unwrap().rows[0][0], Value::Int(1));

    s.set_statement_timeout(None).await.unwrap();
    let cancel = s.cancel_handle();
    let stopper = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(200)).await;
        cancel.cancel().await
    });
    let e = s.run(slow, Kind::Query, &Page::default()).await.unwrap_err();
    assert!(e.message.contains("user request"), "{e}");
    stopper.await.unwrap().unwrap();
    s.close().await;
}

#[tokio::test]
async fn export_and_missing_file() {
    let (dir, c) = fixture().await;
    let mut s = Session::open(&c).await.unwrap();
    let mut w = Writer::new(Vec::new(), ExportFormat::Csv);
    let n = AtomicU64::new(0);
    s.export("SELECT id, name FROM t WHERE id < 3", Kind::Query, &Page::default(), &mut w, &n).await.unwrap();
    let out = String::from_utf8(w.finish().unwrap().0).unwrap();
    assert_eq!(out.replace("\r\n", "\n"), "id,name\n1,ann\n2,bob\n");
    s.close().await;

    let e = Session::open(&conn(&dir.path().join("typo.db"))).await.err().expect("a missing file is not created");
    assert!(e.message.contains("not found"), "{e}");
    assert!(!dir.path().join("typo.db").exists());
}

#[tokio::test]
async fn foreign_keys() {
    let (_dir, c) = fixture().await;
    let mut s = Session::open(&c).await.unwrap();
    for sql in [
        "CREATE TABLE Pair (a INT, b INT, PRIMARY KEY (b, a))",
        "CREATE TABLE link (t_id INT REFERENCES T(ID), x INT, y INT, up INT REFERENCES link(t_id), FOREIGN KEY (x, y) REFERENCES pair)",
    ] {
        s.run(sql, Kind::Other, &Page::default()).await.unwrap();
    }
    let schema = s.schema().await.unwrap();
    let link = schema.find("link").unwrap().1;
    let mut keys: Vec<(String, String, String)> = link.foreign_keys.iter().map(|f| (f.columns.join(","), f.ref_table.clone(), f.ref_columns.join(","))).collect();
    keys.sort();
    let want = [("t_id", "t", "id"), ("up", "link", "t_id"), ("x,y", "Pair", "b,a")].map(|(a, b, c)| (a.to_string(), b.to_string(), c.to_string()));
    assert_eq!(keys, want);
    s.close().await;
}

/// An agent's session reaches no file but its own: SQLite refuses, whatever the text checks saw.
#[tokio::test]
async fn restricted_session_opens_no_other_file() {
    let (dir, c) = fixture().await;
    let other = dir.path().join("other.db");
    std::fs::File::create(&other).unwrap();
    let (new, attach) = (dir.path().join("new.txt"), format!("ATTACH '{}' AS o", other.display()));
    let mut s = Session::open(&c).await.unwrap();
    s.run(&attach, Kind::Other, &Page::default()).await.unwrap();
    s.run("DETACH o", Kind::Other, &Page::default()).await.unwrap();
    s.restrict_files().await.unwrap();
    let expr = format!("ATTACH '{}' || '' AS o", other.display());
    let hidden = format!("SELECT 1; {attach}");
    let vacuum = format!("VACUUM INTO '{}'", new.display());
    for sql in [&attach, &expr, &hidden, &vacuum] {
        let e = s.run(sql, Kind::Other, &Page::default()).await.unwrap_err();
        assert!(e.message.contains("not authorized") || e.message.contains("authorization denied"), "{sql}: {e}");
    }
    assert!(!new.exists());
    // Its own file works as before.
    s.run("DELETE FROM t WHERE id = 1", Kind::Other, &Page::default()).await.unwrap();
    s.run("VACUUM", Kind::Other, &Page::default()).await.unwrap();
    s.close().await;
}
