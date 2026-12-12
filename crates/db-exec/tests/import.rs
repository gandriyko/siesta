//! CSV import: SQLite on a temp file; the servers need `scripts/test-db.sh`.
mod common;

use std::sync::atomic::{AtomicU64, Ordering};

use common::*;
use db_conn::Driver;
use db_exec::{CsvColumn, CsvImport, DbError, Session, csv_mapping, csv_preview};

const GO: fn() -> bool = || true;

/// The way the app does it: preview, mapping by name, import.
async fn import(s: &mut Session, schema: &str, csv: &[u8], go: &(dyn Fn() -> bool + Sync)) -> Result<(u64, Vec<String>), DbError> {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("a.csv");
    std::fs::write(&file, csv).unwrap();
    let p = csv_preview(&file, None).unwrap();
    let table = [("id", false), ("name", true), ("note", false), ("data", true)];
    let map = csv_mapping(&p.first, true, &table.map(|t| t.0.to_string()));
    let columns = map.iter().enumerate().filter_map(|(from, c)| c.map(|c| CsvColumn { from, name: table[c].0.into(), nullable: table[c].1, binary: table[c].0 == "data" })).collect();
    let spec = CsvImport { schema: schema.into(), table: "siesta_im".into(), columns, header: true, delimiter: p.delimiter };
    s.import_csv(&file, &spec, &AtomicU64::new(0), go).await
}

async fn check(s: &mut Session, schema: &str, blob: &str) {
    let _ = try_run(s, "DROP TABLE siesta_im").await;
    run(s, &format!("CREATE TABLE siesta_im (id INT NOT NULL PRIMARY KEY, name VARCHAR(50), note VARCHAR(50) NOT NULL DEFAULT 'd', data {blob})")).await;
    let count = "SELECT count(*) FROM siesta_im";
    // Quotes, line breaks, backslashes, NULL against empty text, bytes; a column the table lacks is skipped.
    let csv = "ID;Name;extra;note;data\n1;\"a;\"\"b\"\"\nc\";x;;\\x01ff\n2;;x;\"\\N\\t'); DROP TABLE siesta_im; --\";\n";
    assert_eq!(import(s, schema, csv.as_bytes(), &GO).await.unwrap().0, 2);
    let o = run(s, "SELECT name, note, data FROM siesta_im ORDER BY id").await;
    assert_eq!(o.rows[0][0].display(), "a;\"b\"\nc");
    assert_eq!((o.rows[0][1].display(), &o.rows[0][2]), ("".into(), &db_exec::Value::Bytes(vec![1, 255])));
    assert_eq!((&o.rows[1][0], o.rows[1][1].display()), (&db_exec::Value::Null, "\\N\\t'); DROP TABLE siesta_im; --".into()));
    // Columns not in the file keep their default; more rows than one batch.
    let many: String = std::iter::once("id\n".to_string()).chain((10..2510).map(|i| format!("{i}\n"))).collect();
    assert_eq!(import(s, schema, many.as_bytes(), &GO).await.unwrap().0, 2500);
    assert_eq!(texts(&run(s, "SELECT note FROM siesta_im WHERE id = 10").await), ["d"]);
    // A bad row late in the file: nothing stays, and the message names its line (a quoted line
    // break before it counts).
    let bad: String = std::iter::once("id,name\n5000,\"two\nlines\"\n".to_string()).chain((5001..5900).map(|i| format!("{},x\n", if i == 5800 { 10 } else { i }))).collect();
    let e = import(s, schema, bad.as_bytes(), &GO).await.unwrap_err();
    assert!(e.message.contains("line 803 of the file"), "{e}");
    assert!(!s.in_transaction());
    assert_eq!(texts(&run(s, count).await), ["2502"]);
    let e = import(s, schema, b"id,name\n6000,x\n6001\n", &GO).await.unwrap_err();
    assert!(e.message.contains("line 3 of the file: 1 column"), "{e}");
    assert_eq!(texts(&run(s, count).await), ["2502"]);
    // Stopped on the way.
    let left = AtomicU64::new(1);
    let go = || left.load(Ordering::SeqCst) > 0 && left.fetch_sub(1, Ordering::SeqCst) > 0;
    let more: String = std::iter::once("id\n".to_string()).chain((10_000..12_000).map(|i| format!("{i}\n"))).collect();
    assert_eq!(import(s, schema, more.as_bytes(), &go).await.unwrap_err().message, "Cancelled");
    assert_eq!(texts(&run(s, count).await), ["2502"]);
    // In the user's transaction a failure undoes the import alone.
    run(s, "BEGIN").await;
    run(s, "INSERT INTO siesta_im (id) VALUES (7000)").await;
    assert!(import(s, schema, b"id\n7001\n7000\n", &GO).await.is_err());
    assert_eq!(import(s, schema, b"id\n7002\n", &GO).await.unwrap().0, 1);
    assert!(s.in_transaction());
    run(s, "COMMIT").await;
    assert_eq!(texts(&run(s, count).await), ["2504"]);
    // Manual commit: it waits.
    s.manual_commit = true;
    import(s, schema, b"id\n8000\n", &GO).await.unwrap();
    assert!(s.in_transaction());
    s.end_transaction(false).await.unwrap();
    assert_eq!(texts(&run(s, count).await), ["2504"]);
    s.manual_commit = false;
    run(s, "DROP TABLE siesta_im").await;
}

#[tokio::test]
async fn sqlite() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("a.db");
    std::fs::write(&db, "").unwrap();
    std::fs::create_dir(dir.path().join("connections")).unwrap();
    let file = |ro: bool| serde_json::json!({"driver": "sqlite", "database": db, "read_only": ro}).to_string();
    std::fs::write(dir.path().join("connections/a.json"), file(false)).unwrap();
    std::fs::write(dir.path().join("connections/ro.json"), file(true)).unwrap();
    let c = db_conn::Connections::load(dir.path());
    let mut s = Session::open(&c.connections["a"]).await.unwrap();
    check(&mut s, "main", "BLOB").await;
    let mut ro = Session::open(&c.connections["ro"]).await.unwrap();
    assert!(import(&mut ro, "main", b"id\n1\n", &GO).await.unwrap_err().refused);
}

#[tokio::test]
#[ignore = "needs docker: scripts/test-db.sh"]
async fn postgres() {
    let mut s = open(Driver::Postgres).await;
    check(&mut s, "public", "BYTEA").await;
    // A value that does not convert names its column.
    run(&mut s, "CREATE TABLE siesta_im (id INT PRIMARY KEY, name TEXT)").await;
    let e = import(&mut s, "public", b"id\n1\nx\n", &GO).await.unwrap_err();
    assert!(e.message.starts_with("line 3 of the file, column id: invalid input syntax"), "{e}");
    run(&mut s, "DROP TABLE siesta_im").await;
}

#[tokio::test]
#[ignore = "needs docker: scripts/test-db.sh"]
async fn mariadb() {
    let mut s = open(Driver::MySql).await;
    check(&mut s, "siesta", "BLOB").await;
}

