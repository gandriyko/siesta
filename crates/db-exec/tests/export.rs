//! Export against real servers. Needs `scripts/test-db.sh`.
mod common;

use std::sync::atomic::AtomicU64;

use common::*;
use db_conn::Driver;
use db_exec::{ExportError, ExportFormat, Page, Session, Writer};
use sql_split::Kind;

async fn export(s: &mut Session, sql: &str, page: &Page, format: ExportFormat) -> Result<(String, u64), ExportError> {
    export_kind(s, sql, Kind::Query, page, format).await
}

async fn export_kind(s: &mut Session, sql: &str, kind: Kind, page: &Page, format: ExportFormat) -> Result<(String, u64), ExportError> {
    let mut w = Writer::new(Vec::new(), format);
    s.export(sql, kind, page, &mut w, &AtomicU64::new(0)).await?;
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
    // No recursive CTE and no `WHERE` without `FROM`: MySQL 5.7 has neither.
    let digits = "(SELECT 0 AS d UNION SELECT 1 UNION SELECT 2 UNION SELECT 3 UNION SELECT 4 UNION SELECT 5 UNION SELECT 6 UNION SELECT 7 UNION SELECT 8 UNION SELECT 9)";
    let sql = format!("SELECT 100 * a.d + 10 * b.d + c.d + 1 AS n FROM {digits} a, {digits} b, {digits} c ORDER BY n DESC");
    let (out, n) = export(&mut s, &sql, &Page::default(), ExportFormat::Csv).await.unwrap();
    assert_eq!(n, 1000);
    assert!(out.starts_with("n\r\n1000\r\n999\r\n"));
    assert_eq!(export(&mut s, "SELECT 1 AS a FROM dual WHERE 1 = 0", &Page::default(), ExportFormat::Csv).await.unwrap().0, "a\r\n");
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

#[tokio::test]
#[ignore = "needs docker: scripts/test-db.sh"]
async fn elastic_exports_every_hit() {
    let mut s = open(Driver::Elastic).await;
    s.max_rows = 10;
    let _ = try_run(&mut s, "DELETE /siesta_export").await;
    // Past the 10 000 hits `from` / `size` can reach; only the last document has `late`.
    let bulk: String = (0..10_500).map(|i| format!("{{\"index\": {{}}}}\n{{\"n\": {i}{}}}\n", if i == 10_499 { ", \"late\": \"x,y\"" } else { "" })).collect();
    run(&mut s, &format!("POST /siesta_export/_bulk?refresh=true\n{bulk}")).await;
    let all = Page::default();
    let search = "GET /siesta_export/_search\n{\"track_total_hits\": false}";
    let (out, n) = export(&mut s, search, &all, ExportFormat::Jsonl).await.unwrap();
    let ids: std::collections::HashSet<String> = out.lines().map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap()["_id"].to_string()).collect();
    assert_eq!((n, ids.len()), (10_500, 10_500));
    assert!(!out.contains("_index"));
    // CSV has the columns of every document; the sort and filters of the panel apply, its page doesn't.
    let page = Page { size: 1, offset: 1, sort: vec![("n".into(), true)], filters: vec![("n".into(), ">=10498".into())] };
    let (out, n) = export(&mut s, search, &page, ExportFormat::Csv).await.unwrap();
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!((n, lines[0]), (2, "_id,n,late"));
    assert!(lines[1].ends_with(",10499,\"x,y\"") && lines[2].ends_with(",10498,"), "{out}");
    assert_eq!(export(&mut s, "GET /siesta_export/_search?q=n:99999999", &all, ExportFormat::Csv).await.unwrap().0, "_id\r\n");
    // The index is told where the request doesn't name it.
    assert!(export(&mut s, "GET /siesta_expor*/_search?size=1", &all, ExportFormat::Csv).await.unwrap().0.starts_with("_id,_index,n"));
    // The statement's own limit stays, in the body and in the path.
    for own in ["GET /siesta_export/_search\n{\"size\": 7}", "GET /siesta_export/_search?size=7"] {
        assert_eq!(export(&mut s, own, &all, ExportFormat::Json).await.unwrap().1, 7, "{own}");
    }
    // `_sql` follows its cursor, whatever format was written.
    for path in ["/_sql", "/_sql?format=txt"] {
        let (out, n) = export_kind(&mut s, &format!("POST {path}\n{{\"query\": \"SELECT n FROM siesta_export ORDER BY n\"}}"), Kind::Read, &all, ExportFormat::Csv).await.unwrap();
        assert_eq!(n, 10_500, "{path}");
        assert!(out.starts_with("n\r\n0\r\n1\r\n"));
    }
    assert_eq!(export_kind(&mut s, "GET /siesta_export/_count", Kind::Read, &all, ExportFormat::Json).await.unwrap().1, 1);
    let e = export(&mut s, "GET /siesta_export/_search\n{\"collapse\": {\"field\": \"n\"}}", &all, ExportFormat::Json).await.unwrap_err();
    assert!(e.to_string().contains("its own `size`"), "{e}");
    // A failed write (a closed pipe) ends it, and no scroll is left open on the server.
    struct Full;
    impl std::io::Write for Full {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::ErrorKind::BrokenPipe.into())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut w = Writer::new(Full, ExportFormat::Jsonl);
    assert!(matches!(s.export(search, Kind::Query, &all, &mut w, &AtomicU64::new(0)).await, Err(ExportError::Write(_))));
    let stats = run(&mut s, "GET /siesta_export/_stats/search").await.raw.unwrap();
    assert_eq!(stats["_all"]["total"]["search"]["scroll_current"], 0, "{stats}");
    // The timeout bounds the whole export.
    s.set_statement_timeout(Some(1)).await.unwrap();
    let e = export(&mut s, search, &all, ExportFormat::Jsonl).await.unwrap_err();
    assert!(e.to_string().contains("stopped after"), "{e}");
    s.set_statement_timeout(None).await.unwrap();
    run(&mut s, "DELETE /siesta_export").await;
}
