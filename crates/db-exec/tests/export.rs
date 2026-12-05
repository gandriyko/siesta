//! Export against real servers. Needs `scripts/test-db.sh`.
mod common;

use std::sync::atomic::AtomicU64;

use common::*;
use db_conn::Driver;
use db_exec::{ExportError, ExportFormat, Page, Session, Writer};
use sql_split::Kind;

async fn export(s: &mut Session, sql: &str, page: &Page, format: ExportFormat) -> Result<(String, u64), ExportError> {
    let mut w = Writer::new(Vec::new(), format);
    s.export(sql, Kind::Query, page, &mut w, &AtomicU64::new(0)).await?;
    let (out, n) = w.finish()?;
    Ok((String::from_utf8(out).unwrap(), n))
}

#[tokio::test]
#[ignore = "needs docker: scripts/test-db.sh"]
async fn postgres_exports_every_row_of_the_session() {
    let mut s = open(Driver::Postgres).await;
    s.max_rows = 10;
    let (_, n) = export(&mut s, "SELECT g FROM generate_series(1, 200000) g", &Page::default(), ExportFormat::Jsonl).await.unwrap();
    assert_eq!(n, 200_000);
    // Temporary tables and uncommitted rows of the session; sort and filter apply, paging doesn't.
    run(&mut s, "BEGIN").await;
    run(&mut s, "CREATE TEMP TABLE e (id int, name text)").await;
    run(&mut s, "INSERT INTO e VALUES (1, 'ab'), (2, 'cd'), (3, 'abc')").await;
    let page = Page { size: 1, offset: 1, sort: vec![("id".into(), true)], filters: vec![("name".into(), "ab".into())] };
    assert_eq!(export(&mut s, "SELECT * FROM e", &page, ExportFormat::Csv).await.unwrap().0, "id,name\r\n3,abc\r\n1,ab\r\n");
    assert_eq!(export(&mut s, "SELECT * FROM e WHERE false", &Page::default(), ExportFormat::Csv).await.unwrap().0, "id,name\r\n");
    run(&mut s, "ROLLBACK").await;
    s.set_statement_timeout(Some(200)).await.unwrap();
    let e = export(&mut s, "SELECT g, pg_sleep(0.05) FROM generate_series(1, 100) g", &Page::default(), ExportFormat::Csv).await.unwrap_err();
    assert!(e.to_string().contains("stopped after"), "{e}");
    run(&mut s, "SELECT 1").await;
}

#[tokio::test]
#[ignore = "needs docker: scripts/test-db.sh"]
async fn mysql_exports_every_row() {
    let mut s = open(Driver::MySql).await;
    s.max_rows = 10;
    let sql = "WITH RECURSIVE g(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM g WHERE n < 1000) SELECT n FROM g ORDER BY n DESC";
    let (out, n) = export(&mut s, sql, &Page::default(), ExportFormat::Csv).await.unwrap();
    assert_eq!(n, 1000);
    assert!(out.starts_with("n\r\n1000\r\n999\r\n"));
    assert_eq!(export(&mut s, "SELECT 1 AS a WHERE false", &Page::default(), ExportFormat::Csv).await.unwrap().0, "a\r\n");
}

#[tokio::test]
#[ignore = "needs docker: scripts/test-db.sh"]
async fn mongo_exports_the_whole_cursor() {
    let mut s = open(Driver::Mongo).await;
    s.max_rows = 10;
    let _ = try_run(&mut s, "db.siesta_export.drop()").await;
    let docs: Vec<String> = (0..500).map(|i| format!("{{_id: {i}}}")).collect();
    run(&mut s, &format!("db.siesta_export.insertMany([{}])", docs.join(", "))).await;
    for sql in ["db.siesta_export.find({})", "db.siesta_export.aggregate([{$match: {}}])"] {
        assert_eq!(export(&mut s, sql, &Page::default(), ExportFormat::Jsonl).await.unwrap().1, 500, "{sql}");
    }
    assert!(export(&mut s, "db.siesta_export.find({})", &Page::default(), ExportFormat::Csv).await.is_err());
}
