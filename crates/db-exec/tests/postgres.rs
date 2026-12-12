//! Needs a running Postgres: `scripts/test-db.sh`.
mod common;

use std::time::{Duration, Instant};

use common::*;
use db_conn::Driver;
use db_exec::{Page, Session, Value};
use serde_json::json;
use sql_split::Kind;

const PG: Driver = Driver::Postgres;

async fn open_pg() -> Session {
    open(PG).await
}

fn other(ty: &str, text: &str) -> Value {
    Value::Other { type_name: ty.into(), text: text.into() }
}

#[tokio::test]
#[ignore = "needs docker: scripts/test-db.sh"]
async fn databases_list_and_override_pg() {
    databases_and_override(PG).await;
}

#[tokio::test]
#[ignore = "needs docker: scripts/test-db.sh"]
async fn list_databases_wrong_name_pg() {
    list_databases_with_wrong_name(PG).await;
}

#[tokio::test]
#[ignore = "needs docker: scripts/test-db.sh"]
async fn encrypted_password_connects_pg() {
    encrypted_password_connects(PG).await;
}

#[tokio::test]
#[ignore = "needs docker: scripts/test-db.sh"]
async fn rejected_login_names_the_fix_pg() {
    rejected_login_names_the_fix(PG).await;
}

#[tokio::test]
#[ignore = "needs docker: scripts/test-db.sh"]
async fn postgres_driver_on_a_mysql_port_fails_fast() {
    wrong_driver_fails_fast(PG, "SIESTA_TEST_MYSQL_URL", false).await;
}

#[tokio::test]
#[ignore = "needs docker: scripts/test-db.sh"]
async fn every_value_type() {
    let mut s = open_pg().await;
    run(&mut s, "CREATE TYPE pg_temp.siesta_mood AS ENUM ('sad', 'happy')").await;
    let sql = "SELECT 1::int2 a_i2, 2::int4 a_i4, 3::int8 a_i8, 1.50::numeric(10,2) a_num, 1.5::float4 a_f4, 2.25::float8 a_f8, \
        true a_bool, 'héllo'::text a_text, 'v'::varchar(5) a_var,'{\"a\":[1,2]}'::json a_json, '{\"b\": null}'::jsonb a_jsonb, \
        '\\xdeadbeef'::bytea a_bytea, '2026-01-02'::date a_date, '2026-01-02 03:04:05'::timestamp a_ts, \
        '2026-01-02 03:04:05+00'::timestamptz a_tstz, '03:04:05'::time a_time, '550e8400-e29b-41d4-a716-446655440000'::uuid a_uuid, \
        ARRAY[1,2,NULL]::int4[] a_arr, ARRAY['a','b \"c\"']::text[] a_tarr, ARRAY[[1,2],[3,4]] a_arr2, \
        'happy'::pg_temp.siesta_mood a_enum, ARRAY['sad']::pg_temp.siesta_mood[] a_enum_arr, interval '1 day 2 hours' a_interval, \
        '10.0.0.1/8'::inet a_inet, NULL::int a_null, '1'::\"char\" a_qchar";
    let o = run(&mut s, sql).await;
    let g = |n: &str| col(&o, n);
    assert_eq!(g("a_i2"), ("int2", &Value::Int(1)));
    assert_eq!(g("a_i4"), ("int4", &Value::Int(2)));
    assert_eq!(g("a_i8"), ("int8", &Value::Int(3)));
    assert_eq!(g("a_num"), ("numeric", &Value::Decimal("1.50".into())));
    assert_eq!(g("a_f4"), ("float4", &Value::Float(1.5)));
    assert_eq!(g("a_f8"), ("float8", &Value::Float(2.25)));
    assert_eq!(g("a_bool"), ("bool", &Value::Bool(true)));
    assert_eq!(g("a_text"), ("text", &Value::Text("héllo".into())));
    assert_eq!(g("a_var"), ("varchar", &Value::Text("v".into())));
    // bpchar keeps its padding unfiltered; the filtered path's `::text` cast trims it.
    assert_eq!(col(&run(&mut s, "SELECT 'ab'::char(4) c").await, "c"), ("char", &Value::Text("ab  ".into())));
    assert_eq!(g("a_json"), ("json", &Value::Json(json!({"a": [1, 2]}))));
    assert_eq!(g("a_jsonb"), ("jsonb", &Value::Json(json!({"b": null}))));
    assert_eq!(g("a_bytea"), ("bytea", &Value::Bytes(vec![0xde, 0xad, 0xbe, 0xef])));
    assert_eq!(g("a_date"), ("date", &Value::DateTime("2026-01-02".into())));
    assert_eq!(g("a_ts"), ("timestamp", &Value::DateTime("2026-01-02 03:04:05".into())));
    assert_eq!(g("a_tstz").0, "timestamptz");
    assert!(matches!(g("a_tstz").1, Value::DateTime(t) if t.starts_with("2026-01-02 03:04:05")));
    assert_eq!(g("a_time"), ("time", &Value::DateTime("03:04:05".into())));
    assert_eq!(g("a_uuid"), ("uuid", &Value::Text("550e8400-e29b-41d4-a716-446655440000".into())));
    assert_eq!(g("a_arr"), ("int4[]", &Value::Json(json!([1, 2, null]))));
    assert_eq!(g("a_tarr"), ("text[]", &Value::Json(json!(["a", "b \"c\""]))));
    assert_eq!(g("a_arr2"), ("int4[]", &Value::Json(json!([[1, 2], [3, 4]]))));
    assert_eq!(g("a_enum"), ("siesta_mood", &other("siesta_mood", "happy")));
    assert_eq!(g("a_enum_arr").1, &Value::Json(json!(["sad"])));
    assert_eq!(g("a_interval"), ("interval", &other("interval", "1 day 02:00:00")));
    assert_eq!(g("a_inet"), ("inet", &other("inet", "10.0.0.1/8")));
    assert_eq!(g("a_null"), ("int4", &Value::Null));
    assert!(matches!(g("a_qchar").1, Value::Text(_) | Value::Other { .. }));
    assert!(o.executed_sql.starts_with("SELECT * FROM (SELECT 1::int2"));
    // The same row through the filtered (extended protocol) path decodes identically.
    let filtered = run_page(&mut s, sql, &page(&[("a_i8", "=3"), ("a_enum", "happy"), ("a_inet", "10.0")])).await;
    assert_eq!(filtered.rows, o.rows);
    assert!(!filtered.params.is_empty());
}

#[tokio::test]
#[ignore = "needs docker: scripts/test-db.sh"]
async fn paging_has_more() {
    let mut s = open_pg().await;
    let sql = "SELECT g AS n FROM generate_series(1, 25) g";
    let p = |offset, size| Page { offset, size, ..Page::default() };
    let o = run_page(&mut s, sql, &p(0, 10)).await;
    assert_eq!(ints(&o), (1..=10).collect::<Vec<_>>());
    assert!(o.has_more && !o.truncated);
    assert!(o.executed_sql.contains("LIMIT 11 OFFSET 0"), "{}", o.executed_sql);
    let o = run_page(&mut s, sql, &p(20, 10)).await;
    assert_eq!(ints(&o), vec![21, 22, 23, 24, 25]);
    assert!(!o.has_more);
    let o = run_page(&mut s, sql, &p(0, 25)).await;
    assert_eq!((o.rows.len(), o.has_more), (25, false));
    // An inner LIMIT and a trailing `;` / comment survive the wrapper.
    let o = run_page(&mut s, "SELECT g FROM generate_series(1, 25) g LIMIT 12 -- c", &p(10, 10)).await;
    assert_eq!((o.rows.len(), o.has_more), (2, false));
    let (sql, kind) = ("SELECT 1;", Kind::Query);
    assert_eq!(s.run(sql, kind, &Page::default()).await.unwrap().rows.len(), 1);
}

#[tokio::test]
#[ignore = "needs docker: scripts/test-db.sh"]
async fn empty_result_keeps_columns() {
    let mut s = open_pg().await;
    let o = run(&mut s, "SELECT 1 AS x, 'a'::text AS y WHERE false").await;
    assert!(o.rows.is_empty());
    assert_eq!(o.columns.iter().map(|c| (c.name.as_str(), c.type_name.as_str())).collect::<Vec<_>>(), [("x", "int4"), ("y", "text")]);
}

async fn people(s: &mut Session) {
    run(s, "CREATE TEMP TABLE people (id int, name text, doc jsonb, born date, score numeric, ok bool, tag text, \"we\"\"ird\" int)").await;
    run(
        s,
        "INSERT INTO people VALUES \
         (1, 'alice', '{\"k\": \"x\"}', '2025-05-05', 1.5, true, 'a', 10), \
         (9, 'Bob 50%', '{\"k\": \"y\"}', '2026-01-01', 9, false, NULL, 20), \
         (10, 'carol_x', '{}', '2026-06-06', 10.25, true, 'b', 30), \
         (100, 'dave', NULL, NULL, NULL, NULL, 'c', 40)",
    )
    .await;
}

async fn ids(s: &mut Session, filters: &[(&str, &str)]) -> Vec<i64> {
    let mut p = page(filters);
    p.sort = vec![("id".into(), false)];
    ints(&run_page(s, "SELECT * FROM people", &p).await)
}

#[tokio::test]
#[ignore = "needs docker: scripts/test-db.sh"]
async fn every_filter_form() {
    let mut s = open_pg().await;
    people(&mut s).await;
    assert_eq!(ids(&mut s, &[("name", "ALI")]).await, [1]);
    assert_eq!(ids(&mut s, &[("name", "50%")]).await, [9]); // literal %
    assert_eq!(ids(&mut s, &[("name", "%")]).await, [9]);
    assert_eq!(ids(&mut s, &[("name", "_")]).await, [10]);
    assert_eq!(ids(&mut s, &[("id", "=9")]).await, [9]);
    assert_eq!(ids(&mut s, &[("id", "!=9")]).await, [1, 10, 100]);
    assert_eq!(ids(&mut s, &[("id", ">9")]).await, [10, 100]); // numeric, not text, ordering
    assert_eq!(ids(&mut s, &[("id", ">=9")]).await, [9, 10, 100]);
    assert_eq!(ids(&mut s, &[("id", "<10")]).await, [1, 9]);
    assert_eq!(ids(&mut s, &[("id", "<=10")]).await, [1, 9, 10]);
    assert_eq!(ids(&mut s, &[("born", "<=2026-01-01")]).await, [1, 9]);
    assert_eq!(ids(&mut s, &[("score", ">9.5")]).await, [10]);
    assert_eq!(ids(&mut s, &[("ok", "=true")]).await, [1, 10]);
    assert_eq!(ids(&mut s, &[("tag", "null")]).await, [9]);
    assert_eq!(ids(&mut s, &[("tag", "!null")]).await, [1, 10, 100]);
    assert_eq!(ids(&mut s, &[("id", "1, 10")]).await, [1, 10]);
    assert_eq!(ids(&mut s, &[("name", "alice,dave")]).await, [1, 100]);
    assert_eq!(ids(&mut s, &[("doc", "\"y\"")]).await, [9]); // json compared as text
    assert_eq!(ids(&mut s, &[("doc", "={}")]).await, [10]);
    assert_eq!(ids(&mut s, &[("we\"ird", ">=30")]).await, [10, 100]);
    assert_eq!(ids(&mut s, &[("id", ">1"), ("name", "o")]).await, [9, 10]);
    assert_eq!(ids(&mut s, &[("id", "")]).await, [1, 9, 10, 100]);
    // Values are parameters: this is just a string that matches nothing.
    assert!(ids(&mut s, &[("name", "'; DROP TABLE people; --")]).await.is_empty());
    assert!(ids(&mut s, &[("name", "=x' OR '1'='1")]).await.is_empty());
    assert_eq!(ids(&mut s, &[]).await.len(), 4);
}

#[tokio::test]
#[ignore = "needs docker: scripts/test-db.sh"]
async fn bad_filter_value_is_a_server_error() {
    let mut s = open_pg().await;
    people(&mut s).await;
    let e = try_run_page(&mut s, "SELECT id FROM people", &page(&[("id", ">abc")])).await.unwrap_err();
    assert_eq!(e.code.as_deref(), Some("22P02"));
    // ...and the session survives.
    assert_eq!(ints(&run(&mut s, "SELECT 1").await), [1]);
}

#[tokio::test]
#[ignore = "needs docker: scripts/test-db.sh"]
async fn sort_multi_column_and_count() {
    let mut s = open_pg().await;
    let sql = "SELECT g % 3 AS m, g AS n FROM generate_series(1, 9) g";
    let o = run_page(&mut s, sql, &sorted(&[("m", false), ("n", true)])).await;
    let rows: Vec<(i64, i64)> = o.rows.iter().map(|r| (r[0].display().parse().unwrap(), r[1].display().parse().unwrap())).collect();
    assert_eq!(rows, [(0, 9), (0, 6), (0, 3), (1, 7), (1, 4), (1, 1), (2, 8), (2, 5), (2, 2)]);
    assert!(o.executed_sql.contains("ORDER BY q.\"m\", q.\"n\" DESC"));
    // Sort works together with typed filters (outer text casts must not change the ordering type).
    let mut p = sorted(&[("n", true)]);
    p.filters = vec![("m".into(), "=1".into())];
    assert_eq!(ints(&run_page(&mut s, "SELECT g AS n, g % 3 AS m FROM generate_series(7, 12) g", &p).await), [10, 7]);
    let o = run_page(&mut s, "SELECT g AS n FROM generate_series(1, 100) g", &sorted(&[("n", true)])).await;
    assert_eq!(ints(&o)[..2], [100, 99]);
    // 9 ordered as text would come after 10.
    let o = run_page(&mut s, "SELECT g AS n FROM generate_series(1, 12) g", &Page { sort: vec![("n".into(), false)], filters: vec![("n".into(), ">=9".into())], ..Page::default() }).await;
    assert_eq!(ints(&o), [9, 10, 11, 12]);

    assert_eq!(s.count(sql, &[]).await.unwrap(), 9);
    assert_eq!(s.count("SELECT g AS n FROM generate_series(1, 9) g;", &[("n".into(), ">=7".into())]).await.unwrap(), 3);
    assert_eq!(s.count("SELECT g AS n FROM generate_series(1, 9) g", &[("n".into(), "null".into())]).await.unwrap(), 0);
}

#[tokio::test]
#[ignore = "needs docker: scripts/test-db.sh"]
async fn dml_rows_affected_and_returning() {
    let mut s = open_pg().await;
    let o = run(&mut s, "CREATE TEMP TABLE d (id serial, v int)").await;
    assert_eq!((o.rows_affected, o.rows.len()), (Some(0), 0));
    let o = run(&mut s, "INSERT INTO d (v) SELECT g FROM generate_series(1, 5) g").await;
    assert_eq!(o.rows_affected, Some(5));
    assert!(!o.has_more);
    let o = run(&mut s, "UPDATE d SET v = v * 10 WHERE id <= 3 RETURNING id, v").await;
    assert_eq!(o.rows_affected, Some(3));
    assert_eq!(o.rows.len(), 3);
    assert_eq!(o.columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["id", "v"]);
    assert_eq!(o.rows[0], [Value::Int(1), Value::Int(10)]);
    let o = run(&mut s, "UPDATE d SET v = 0 WHERE id > 100 RETURNING id").await;
    assert_eq!((o.rows_affected, o.rows.len()), (Some(0), 0));
    assert_eq!(o.columns.len(), 1); // columns even without rows
    assert_eq!(run(&mut s, "DELETE FROM d").await.rows_affected, Some(5));
    // A script of several statements is one run.
    let o = s.run("INSERT INTO d (v) VALUES (1); INSERT INTO d (v) VALUES (2), (3)", Kind::Other, &Page::default()).await.unwrap();
    assert_eq!(o.rows_affected, Some(3));
}

#[tokio::test]
#[ignore = "needs docker: scripts/test-db.sh"]
async fn show_explain_and_truncation() {
    let mut s = open_pg().await;
    let o = run(&mut s, "SHOW server_version").await;
    assert_eq!(o.rows.len(), 1);
    assert_eq!(o.columns[0].name, "server_version");
    assert_eq!(o.rows_affected, None);
    let o = run(&mut s, "EXPLAIN SELECT 1").await;
    assert!(o.rows[0][0].display().contains("Result"), "{:?}", o.rows);
    assert!(o.executed_sql.starts_with("EXPLAIN"));

    s.max_rows = 5;
    let o = run(&mut s, "SHOW ALL").await;
    assert_eq!(o.rows.len(), 5);
    assert!(o.truncated);
    // The session is usable right after a cut-off stream.
    assert_eq!(ints(&run(&mut s, "SELECT 7").await), [7]);
    s.max_rows = 10_000;
    let o = run(&mut s, "SHOW ALL").await;
    assert!(!o.truncated && o.rows.len() > 5);
}

#[tokio::test]
#[ignore = "needs docker: scripts/test-db.sh"]
async fn session_state_and_transactions() {
    let mut s = open_pg().await;
    run(&mut s, "SET application_name = 'siesta_state'").await;
    run(&mut s, "CREATE TEMP TABLE keep (a int)").await;
    run(&mut s, "INSERT INTO keep VALUES (1)").await;
    assert_eq!(texts(&run(&mut s, "SHOW application_name").await), ["siesta_state"]);
    assert_eq!(ints(&run(&mut s, "SELECT count(*) FROM keep").await), [1]);

    assert!(!s.in_transaction());
    assert!(run(&mut s, "BEGIN").await.in_transaction);
    assert!(s.in_transaction());
    run(&mut s, "INSERT INTO keep VALUES (2)").await;
    let o = run(&mut s, "SELECT count(*) FROM keep").await;
    assert!(o.in_transaction);
    assert_eq!(ints(&o), [2]);
    // An error leaves the transaction open (aborted) until ROLLBACK.
    assert!(try_run(&mut s, "SELECT nope").await.is_err());
    assert!(s.in_transaction());
    assert!(!run(&mut s, "ROLLBACK").await.in_transaction);
    assert_eq!(ints(&run(&mut s, "SELECT count(*) FROM keep").await), [1]);

    run(&mut s, "START TRANSACTION").await;
    run(&mut s, "INSERT INTO keep VALUES (3)").await;
    assert!(!run(&mut s, "COMMIT").await.in_transaction);
    assert_eq!(ints(&run(&mut s, "SELECT count(*) FROM keep").await), [2]);
}

#[tokio::test]
#[ignore = "needs docker: scripts/test-db.sh"]
async fn read_only_schema_and_init_sql() {
    let mut c = connection(PG);
    c.read_only = true;
    c.schema = Some("pg_catalog, public".into());
    c.init_sql = Some("SET application_name = 'from_init'; SET extra_float_digits = 0;".into());
    let mut s = Session::open(&c).await.unwrap();
    assert_eq!(texts(&run(&mut s, "SHOW application_name").await), ["from_init"]);
    assert_eq!(texts(&run(&mut s, "SHOW search_path").await), ["pg_catalog, public"]);
    assert_eq!(texts(&run(&mut s, "SHOW default_transaction_read_only").await), ["on"]);
    assert_eq!(ints(&run(&mut s, "SELECT 1").await), [1]);
}

#[tokio::test]
#[ignore = "needs docker: scripts/test-db.sh"]
async fn read_only_refuses_writes_client_side() {
    let mut w = open_pg().await;
    run(&mut w, "DROP TABLE IF EXISTS ro_client").await;
    run(&mut w, "CREATE TABLE ro_client (a int)").await;
    run(&mut w, "INSERT INTO ro_client VALUES (1)").await;
    let mut c = connection(PG);
    c.read_only = true;
    let mut s = Session::open(&c).await.unwrap();
    for (sql, word) in [("UPDATE ro_client SET a = 2", "UPDATE"), ("DROP TABLE ro_client", "DROP"), ("SELECT * INTO ro_copy FROM ro_client", "SELECT")] {
        let e = try_run(&mut s, sql).await.unwrap_err();
        // The client's refusal: no SQLSTATE (the server never saw it).
        assert!(e.refused && e.code.is_none() && e.message.starts_with(&format!("Read-only connection: {word}")), "{sql}: {e:?}");
    }
    assert_eq!(ints(&run(&mut w, "SELECT a FROM ro_client").await), [1]);
    assert_eq!(ints(&run(&mut s, "SELECT a FROM ro_client").await), [1]);
    run(&mut s, "SET application_name = 'ro'").await;
    run(&mut s, "BEGIN").await;
    run(&mut s, "ROLLBACK").await;
    run(&mut w, "DROP TABLE ro_client").await;
}

#[tokio::test]
#[ignore = "needs docker: scripts/test-db.sh"]
async fn error_position_is_mapped_through_the_wrapper() {
    let mut s = open_pg().await;
    let e = try_run(&mut s, "SELECT * FROM nope_missing;").await.unwrap_err();
    assert_eq!(e.code.as_deref(), Some("42P01"));
    assert!(e.message.contains("nope_missing"));
    assert_eq!(e.position, Some(15));
    // Chars, not bytes.
    let e = try_run(&mut s, "SELECT 'é' FROM nope_missing").await.unwrap_err();
    assert_eq!(e.position, Some(17));
    // Also behind a filter wrapper (longer prefix).
    let e = try_run_page(&mut s, "SELECT 1 AS a FROM nope_missing", &page(&[("a", "=1")])).await;
    let e = e.unwrap_err();
    assert_eq!((e.code.as_deref(), e.position), (Some("42P01"), Some(20)));
    // Unwrapped statements keep the server's position.
    let e = try_run(&mut s, "SHOW nope_missing").await.unwrap_err();
    assert_eq!(e.code.as_deref(), Some("42704"));
    // An error in the wrapper part has no position in the user's text.
    let e = try_run_page(&mut s, "SELECT 1 AS a", &sorted(&[("zz", false)])).await.unwrap_err();
    assert_eq!((e.code.as_deref(), e.position), (Some("42703"), None));
    // Hint and detail come through.
    run(&mut s, "CREATE TEMP TABLE u (a int PRIMARY KEY)").await;
    run(&mut s, "INSERT INTO u VALUES (1)").await;
    let e = try_run(&mut s, "INSERT INTO u VALUES (1)").await.unwrap_err();
    assert_eq!(e.code.as_deref(), Some("23505"));
    assert!(e.detail.as_deref().unwrap_or("").contains("already exists"), "{e:?}");
    let e = try_run(&mut s, "SELECT * FROM generate_series(1, 2) g ORDER BY nope(1").await.unwrap_err();
    assert_eq!(e.code.as_deref(), Some("42601"));
}

#[tokio::test]
#[ignore = "needs docker: scripts/test-db.sh"]
async fn cancel_returns_quickly_and_session_survives() {
    let mut s = open_pg().await;
    run(&mut s, "SET application_name = 'survivor'").await;
    let handle = s.cancel_handle();
    let started = Instant::now();
    let (res, cancelled) = tokio::join!(try_run(&mut s, "SELECT pg_sleep(10)"), async {
        tokio::time::sleep(Duration::from_millis(400)).await;
        handle.cancel().await
    });
    cancelled.unwrap();
    assert!(started.elapsed() < Duration::from_secs(5), "took {:?}", started.elapsed());
    assert_eq!(res.unwrap_err().code.as_deref(), Some("57014"));
    // Same session: state is still there.
    assert_eq!(texts(&run(&mut s, "SHOW application_name").await), ["survivor"]);
}

#[tokio::test]
#[ignore = "needs docker: scripts/test-db.sh"]
async fn cancel_refuses_a_backend_that_no_longer_looks_like_this_session() {
    let mut s = open_pg().await;
    let handle = s.cancel_handle();
    // A change the session cannot see (as when a pooler hands the backend to another client).
    run(&mut s, "SELECT set_config('applica' || 'tion_name', 'someone_else', false)").await;
    let (res, cancelled) = tokio::join!(try_run(&mut s, "SELECT pg_sleep(1)"), async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        handle.cancel().await
    });
    assert!(cancelled.unwrap_err().message.contains("Nothing cancelled"));
    assert!(res.is_ok(), "the statement was not cancelled");
}

#[tokio::test]
#[ignore = "needs docker: scripts/test-db.sh"]
async fn reconnects_after_the_backend_is_killed() {
    let mut s = open_pg().await;
    run(&mut s, "SET application_name = 'before_kill'").await;
    let old = s.backend_id();
    let mut other = open_pg().await;
    run(&mut other, &format!("SELECT pg_terminate_backend({old})")).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let o = run(&mut s, "SHOW application_name").await;
    assert!(o.notices.iter().any(|n| n.contains("lost")), "{:?}", o.notices);
    assert!(texts(&o)[0].starts_with("siesta-"), "{:?}", texts(&o)); // fresh connection: session state is gone
    assert_ne!(s.backend_id(), old);
    assert!(run(&mut s, "SELECT 1").await.notices.is_empty());
}

#[tokio::test]
#[ignore = "needs docker: scripts/test-db.sh"]
async fn lost_connection_does_not_rerun_dml() {
    let mut s = open_pg().await;
    let old = s.backend_id();
    let mut other = open_pg().await;
    run(&mut other, &format!("SELECT pg_terminate_backend({old})")).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let e = try_run(&mut s, "CREATE TABLE IF NOT EXISTS siesta_never_rerun (a int)").await.unwrap_err();
    assert!(e.connection_lost && e.message.contains("may or may not have run"), "{e:?}");
    assert_ne!(s.backend_id(), old);
    assert_eq!(ints(&run(&mut s, "SELECT 1").await), [1]); // session is usable
    let o = run(&mut s, "SELECT to_regclass('siesta_never_rerun')::text").await;
    assert_eq!(o.rows[0][0], Value::Null); // the statement was not rerun
}

#[tokio::test]
#[ignore = "needs docker: scripts/test-db.sh"]
async fn bad_credentials_are_an_error_not_a_panic() {
    let mut c = connection(PG);
    c.password = Some("wrong".into());
    let e = Session::open(&c).await.err().expect("must fail");
    assert!(e.code.is_some() || !e.message.is_empty());
}

#[tokio::test]
#[ignore = "needs docker: scripts/test-db.sh"]
async fn explain_analyze_dml_is_never_rerun_after_a_lost_connection() {
    let mut s = open_pg().await;
    let old = s.backend_id();
    let mut other = open_pg().await;
    run(&mut other, &format!("SELECT pg_terminate_backend({old})")).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    // Classified Other (it executes the DELETE), so the reconnect reports instead of rerunning.
    let e = try_run(&mut s, "EXPLAIN ANALYZE DELETE FROM pg_temp.siesta_nothing WHERE false").await.unwrap_err();
    assert!(e.connection_lost && e.message.contains("may or may not have run"), "{e:?}");
}

#[tokio::test]
#[ignore = "needs docker: scripts/test-db.sh"]
async fn repeated_column_names_with_filter_and_sort_run_unwrapped() {
    let mut s = open_pg().await;
    let join = "SELECT * FROM (SELECT 1 AS id, 'a' AS x) a JOIN (SELECT 1 AS id, 'b' AS y) b ON a.id = b.id";
    // A plain page works as a wrapper.
    assert!(run(&mut s, join).await.wrapped);
    // Filter / sort on a repeated name would be "ambiguous": unwrapped, with a note.
    for p in [page(&[("id", "=1")]), sorted(&[("id", true)])] {
        let o = run_page(&mut s, join, &p).await;
        assert!(!o.wrapped && !o.has_more && o.rows.len() == 1, "{:?}", o.executed_sql);
        assert!(o.notices.iter().any(|n| n.contains("`id` repeats")), "{:?}", o.notices);
    }
}

#[tokio::test]
#[ignore = "needs docker: scripts/test-db.sh"]
async fn only_the_first_of_several_result_sets_is_shown() {
    let mut s = open_pg().await;
    // Simple protocol: three statements, three result sets with different columns.
    let o = s.run("SELECT 1 AS a; SELECT 'x' AS b, 2 AS c; SELECT 3 AS d", Kind::Other, &Page::default()).await.unwrap();
    assert_eq!(o.columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["a"]);
    assert_eq!(ints(&o), [1]);
    assert!(o.notices.contains(&"2 more result sets not shown".to_string()), "{:?}", o.notices);
}

#[tokio::test]
#[ignore = "needs docker: scripts/test-db.sh"]
async fn read_only_refuses_switching_to_read_write() {
    let mut c = connection(PG);
    c.read_only = true;
    let mut s = Session::open(&c).await.unwrap();
    for sql in [
        "BEGIN READ WRITE",
        "SET default_transaction_read_only = off",
        "SET SESSION CHARACTERISTICS AS TRANSACTION READ WRITE",
        "RESET ALL",
        "SELECT set_config('default_transaction_read_only', 'off', false)",
    ] {
        let e = try_run(&mut s, sql).await.unwrap_err();
        assert!(e.refused && e.code.is_none(), "{sql}: {e:?}");
    }
    assert_eq!(texts(&run(&mut s, "SHOW default_transaction_read_only").await), ["on"]);
}

#[tokio::test]
#[ignore = "needs docker: scripts/test-db.sh"]
async fn read_only_and_lexer_state_reapplied_before_every_statement() {
    let mut c = connection(PG);
    c.read_only = true;
    let mut s = Session::open(&c).await.unwrap();
    // Lifts the text check can't spell out are undone before the next statement.
    run(&mut s, "SELECT set_config('default_transaction_' || 'read_only', 'off', false)").await;
    assert_eq!(texts(&run(&mut s, "SHOW default_transaction_read_only").await), ["on"]);
    run(&mut s, "SELECT set_config('standard_conforming_strings', 'off', false)").await;
    assert_eq!(texts(&run(&mut s, "SHOW standard_conforming_strings").await), ["on"]);
    // A failed transaction still ends: COMMIT / ROLLBACK skip the guard.
    run(&mut s, "BEGIN").await;
    assert!(try_run(&mut s, "SELECT 1/0").await.is_err());
    run(&mut s, "ROLLBACK").await;
    assert_eq!(ints(&run(&mut s, "SELECT 1").await), [1]);
}

#[tokio::test]
#[ignore = "needs docker: scripts/test-db.sh"]
async fn statement_timeout_survives_a_reconnect_and_cancel_follows_it() {
    let mut s = open_pg().await;
    s.set_statement_timeout(Some(1500)).await.unwrap();
    assert_eq!(texts(&run(&mut s, "SHOW statement_timeout").await), ["1500ms"]);
    let handle = s.cancel_handle();
    let old = s.backend_id();
    let mut other = open_pg().await;
    run(&mut other, &format!("SELECT pg_terminate_backend({old})")).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(texts(&run(&mut s, "SHOW statement_timeout").await), ["1500ms"]); // reapplied
    assert_ne!(s.backend_id(), old);
    // The handle taken before the reconnect cancels the new backend.
    s.set_statement_timeout(None).await.unwrap();
    let started = Instant::now();
    let (res, cancelled) = tokio::join!(try_run(&mut s, "SELECT pg_sleep(10)"), async {
        tokio::time::sleep(Duration::from_millis(400)).await;
        handle.cancel().await
    });
    cancelled.unwrap();
    assert!(started.elapsed() < Duration::from_secs(5), "took {:?}", started.elapsed());
    assert_eq!(res.unwrap_err().code.as_deref(), Some("57014"));
}

/// `EXPLAIN` through a session, then `plan::parse` on the rows the server returned.
async fn explain(s: &mut Session, sql: &str) -> (db_exec::Outcome, Option<db_exec::plan::Plan>) {
    let o = run(s, sql).await;
    let plan = db_exec::plan::parse(sql, sql_split::Dialect::Postgres, &o);
    (o, plan)
}

#[tokio::test]
#[ignore = "needs docker: scripts/test-db.sh"]
async fn explain_plans_parse() {
    use db_exec::plan::Basis;
    let mut s = open_pg().await;
    for sql in [
        "DROP TABLE IF EXISTS siesta_plan_pu, siesta_plan_pt",
        "CREATE TABLE siesta_plan_pt AS SELECT g id, g % 10 grp, md5(g::text) v FROM generate_series(1, 1000) g",
        "ALTER TABLE siesta_plan_pt ADD PRIMARY KEY (id)",
        "CREATE TABLE siesta_plan_pu AS SELECT g id, g % 50 + 1 pt_id FROM generate_series(1, 1000) g",
        "ANALYZE siesta_plan_pt",
        "ANALYZE siesta_plan_pu",
    ] {
        run(&mut s, sql).await;
    }
    let sum = |p: &db_exec::plan::Plan| p.nodes.iter().map(|n| n.share).sum::<f64>();

    // Plain EXPLAIN: estimated cost, an index scan.
    let (_, p) = explain(&mut s, "EXPLAIN SELECT * FROM siesta_plan_pt WHERE id = 5").await;
    let p = p.expect("plain plan");
    assert_eq!(p.basis, Basis::Cost);
    assert!(p.nodes[0].label.starts_with("Index Scan"), "{}", p.nodes[0].label);

    // ANALYZE BUFFERS, nested loop forced; the text and the FORMAT JSON plans carry the same labels.
    run(&mut s, "SET enable_hashjoin = off").await;
    run(&mut s, "SET enable_mergejoin = off").await;
    let join = "SELECT * FROM siesta_plan_pu u JOIN siesta_plan_pt t ON t.id = u.pt_id WHERE u.id < 50";
    let (o_text, text) = explain(&mut s, &format!("EXPLAIN (ANALYZE, BUFFERS) {join}")).await;
    let text = text.expect("analyze plan");
    assert_eq!(text.basis, Basis::Time);
    assert!(text.execution_ms.is_some());
    assert!(text.nodes.iter().any(|n| n.actual.is_some_and(|a| a.loops > 1.0)));
    assert!((sum(&text) - 1.0).abs() < 1e-9 || sum(&text) == 0.0, "{}", sum(&text));
    assert!(o_text.rows.len() > 3);
    let (o_json, json) = explain(&mut s, &format!("EXPLAIN (ANALYZE, FORMAT JSON) {join}")).await;
    assert_eq!(o_json.rows.len(), 1);
    let json = json.expect("json plan");
    assert_eq!(json.basis, Basis::Time);
    assert!(json.execution_ms.is_some());
    let labels = |p: &db_exec::plan::Plan| p.nodes.iter().map(|n| (n.depth, n.label.clone())).collect::<Vec<_>>();
    assert_eq!(labels(&text), labels(&json));
    run(&mut s, "RESET enable_hashjoin").await;
    run(&mut s, "RESET enable_mergejoin").await;

    // MATERIALIZED CTE and an InitPlan.
    let cte = "EXPLAIN (ANALYZE) WITH c AS MATERIALIZED (SELECT id FROM siesta_plan_pt WHERE id < 20) \
        SELECT c.id, (SELECT max(id) FROM siesta_plan_pu) m FROM c";
    let p = explain(&mut s, cte).await.1.expect("cte plan");
    let groups: Vec<&str> = p.nodes.iter().filter_map(|n| n.group.as_deref()).collect();
    assert!(groups.contains(&"CTE c"), "{groups:?}");
    assert!(groups.iter().any(|g| g.starts_with("InitPlan")), "{groups:?}");

    // Parallel Gather.
    for set in [
        "SET parallel_setup_cost = 0",
        "SET parallel_tuple_cost = 0",
        "SET min_parallel_table_scan_size = 0",
        "SET max_parallel_workers_per_gather = 2",
    ] {
        run(&mut s, set).await;
    }
    let p = explain(&mut s, "EXPLAIN ANALYZE SELECT count(*) FROM siesta_plan_pt").await.1.expect("parallel plan");
    assert!(p.nodes.iter().any(|n| n.label.starts_with("Gather")), "{:?}", p.nodes.iter().map(|n| &n.label).collect::<Vec<_>>());
    assert!(p.nodes.iter().all(|n| n.share.is_finite() && n.self_weight.is_finite()));
    run(&mut s, "RESET ALL").await;

    // EXPLAIN ANALYZE DELETE runs the delete: the kind is Other, the plan still parses.
    let delete = "EXPLAIN ANALYZE DELETE FROM siesta_plan_pt WHERE id < 10";
    assert_eq!(sql_split::split(delete, sql_split::Dialect::Postgres).statements[0].kind, Kind::Other);
    run(&mut s, "BEGIN").await;
    let p = explain(&mut s, delete).await.1.expect("delete plan");
    run(&mut s, "ROLLBACK").await;
    assert!(p.nodes[0].label.starts_with("Delete on"), "{}", p.nodes[0].label);
    assert_eq!(texts(&run(&mut s, "SELECT count(*)::text FROM siesta_plan_pt").await), ["1000"]);

    // YAML is not read.
    let (o, p) = explain(&mut s, "EXPLAIN (FORMAT YAML) SELECT 1").await;
    assert!(!o.rows.is_empty());
    assert!(p.is_none());

    run(&mut s, "DROP TABLE siesta_plan_pu, siesta_plan_pt").await;
}

#[tokio::test]
#[ignore = "needs docker: scripts/test-db.sh"]
async fn agent_on_protected_cannot_lift_the_statement_timeout() {
    let mut s = open_agent(PG).await;
    // A function call the text check lets through (the name is looked up at run time) lifts the setting,
    // but the next statement gets it back.
    run(&mut s, "SELECT set_config(name, '0', false) FROM pg_settings WHERE name LIKE 'statement_t%'").await;
    let started = Instant::now();
    let e = try_run(&mut s, "SELECT pg_sleep(3)").await.unwrap_err();
    assert_eq!(e.code.as_deref(), Some("57014"), "{e:?}");
    assert!(started.elapsed() < Duration::from_millis(2800), "took {:?}", started.elapsed());
    // A name built with `||` is refused too.
    assert!(try_run(&mut s, "SELECT set_config('statement_' || 'timeout', '0', false)").await.unwrap_err().refused);
    // The plain forms are refused with a reason.
    for sql in ["SET statement_timeout = 0", "SELECT set_config('statement_timeout','0',false)", "RESET ALL", "SET LOCAL statement_timeout TO DEFAULT"] {
        let e = try_run(&mut s, sql).await.unwrap_err();
        assert!(e.refused && e.message.contains("statement timeout"), "{sql}: {e:?}");
    }
    // Inside a transaction, and after a failed statement in it (25P02 until ROLLBACK).
    run(&mut s, "BEGIN").await;
    run(&mut s, "SELECT set_config(name, '0', true) FROM pg_settings WHERE name LIKE 'statement_t%'").await;
    let e = try_run(&mut s, "SELECT pg_sleep(3)").await.unwrap_err();
    assert_eq!(e.code.as_deref(), Some("57014"), "{e:?}");
    let e = try_run(&mut s, "SELECT 1").await.unwrap_err();
    assert_eq!(e.code.as_deref(), Some("25P02"), "{e:?}");
    run(&mut s, "ROLLBACK").await;
    run(&mut s, "BEGIN").await;
    assert_eq!(ints(&run(&mut s, "SELECT 1").await), [1]);
    run(&mut s, "COMMIT").await;
    assert_eq!(texts(&run(&mut s, "SHOW statement_timeout").await), ["1500ms"]);
    assert_eq!(ints(&run(&mut s, "SELECT 1").await), [1]);
}

#[tokio::test]
#[ignore = "needs docker: scripts/test-db.sh"]
async fn person_can_lift_the_statement_timeout() {
    let mut s = open_pg().await;
    s.set_statement_timeout(Some(1500)).await.unwrap();
    run(&mut s, "SET statement_timeout = 0").await;
    let started = Instant::now();
    run(&mut s, "SELECT pg_sleep(3)").await;
    assert!(started.elapsed() >= Duration::from_secs(3), "took {:?}", started.elapsed());
}

#[tokio::test]
#[ignore = "needs docker: scripts/test-db.sh"]
async fn manual_commit() {
    let mut s = open(PG).await;
    run(&mut s, "DROP TABLE IF EXISTS siesta_mc").await;
    run(&mut s, "CREATE TABLE siesta_mc (id int PRIMARY KEY)").await;
    s.manual_commit = true;
    let count = "SELECT count(*)::int FROM siesta_mc";
    // Reads and SET open nothing; the first change does, and another session sees it after Commit.
    run(&mut s, count).await;
    run(&mut s, "SET search_path = public").await;
    assert!(!s.in_transaction());
    assert!(run(&mut s, "INSERT INTO siesta_mc VALUES (1)").await.in_transaction);
    let mut other = open(PG).await;
    assert_eq!(texts(&run(&mut other, count).await), ["0"]);
    s.end_transaction(true).await.unwrap();
    assert!(!s.in_transaction());
    assert_eq!(texts(&run(&mut other, count).await), ["1"]);
    // DDL rolls back too.
    run(&mut s, "DROP TABLE siesta_mc").await;
    s.end_transaction(false).await.unwrap();
    assert_eq!(texts(&run(&mut s, count).await), ["1"]);
    // The first statement failed: no failed transaction is left behind.
    assert!(try_run(&mut s, "INSERT INTO siesta_mc VALUES (1)").await.is_err());
    assert!(!s.in_transaction());
    // A later one failed: Commit refuses instead of rolling back silently.
    run(&mut s, "INSERT INTO siesta_mc VALUES (2)").await;
    assert!(try_run(&mut s, "INSERT INTO siesta_mc VALUES (2)").await.is_err());
    assert!(s.end_transaction(true).await.unwrap_err().message.contains("Roll it back"));
    assert!(s.in_transaction());
    // A written COMMIT says what happened.
    let o = run(&mut s, "COMMIT").await;
    assert!(!o.in_transaction && o.notices[0].contains("nothing was saved"), "{:?}", o.notices);
    // What can't be in a transaction runs at once, but never kills an open one.
    let o = run(&mut s, "VACUUM siesta_mc").await;
    assert!(!o.in_transaction && o.notices[0].contains("took effect at once"));
    run(&mut s, "INSERT INTO siesta_mc VALUES (3)").await;
    assert!(try_run(&mut s, "VACUUM siesta_mc").await.unwrap_err().refused);
    s.end_transaction(true).await.unwrap();
    assert_eq!(texts(&run(&mut s, count).await), ["2"]);
    // A server refusal the list doesn't know: the hint names the way out.
    run(&mut s, "CREATE OR REPLACE PROCEDURE siesta_mc_p() LANGUAGE plpgsql AS $$ BEGIN COMMIT; END $$").await;
    s.end_transaction(true).await.unwrap();
    let e = try_run(&mut s, "CALL siesta_mc_p()").await.unwrap_err();
    assert!(e.hint.unwrap().contains("Manual commit") && !s.in_transaction());
    // A COMMIT that fails ends the transaction.
    s.manual_commit = false;
    run(&mut s, "CREATE TABLE siesta_mc_c (id int REFERENCES siesta_mc DEFERRABLE INITIALLY DEFERRED)").await;
    s.manual_commit = true;
    run(&mut s, "INSERT INTO siesta_mc_c VALUES (99)").await;
    assert_eq!(s.end_transaction(true).await.unwrap_err().code.as_deref(), Some("23503"));
    assert!(!s.in_transaction());
    // The connection died while idle: reopened before anything ran, so the change is safe to run.
    run(&mut other, &format!("SELECT pg_terminate_backend({})", s.backend_id())).await;
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let o = run(&mut s, "INSERT INTO siesta_mc VALUES (4)").await;
    assert!(o.in_transaction && o.notices[0].contains("reopened"), "{:?}", o.notices);
    s.end_transaction(false).await.unwrap();
    run(&mut other, "DROP TABLE siesta_mc, siesta_mc_c; DROP PROCEDURE siesta_mc_p()").await;
}
