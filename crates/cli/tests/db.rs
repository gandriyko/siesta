//! CLI against real servers: `scripts/test-db.sh` (Docker Postgres 25432 / MariaDB 23306).

use serde_json::{Value, json};

#[path = "db/mysql_compat.rs"]
mod mysql_compat;

/// Tests share the process environment (`SIESTA_CONFIG_DIR`, `SIESTA_DATA_DIR`), so a fixture holds this for its lifetime.
static ENV: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct Fixture {
    dir: tempfile::TempDir,
    driver: &'static str,
    _env: std::sync::MutexGuard<'static, ()>,
}

impl Fixture {
    fn new(driver: &'static str, url_var: &str) -> Fixture {
        let env = ENV.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        // The password stays out of the files: the url comes from the environment (`${env:}`).
        let cfg = dir.path().join("config");
        std::fs::create_dir_all(cfg.join("connections")).unwrap();
        unsafe { std::env::set_var("SIESTA_CONFIG_DIR", &cfg) };
        unsafe { std::env::set_var("SIESTA_DATA_DIR", dir.path().join("data")) };
        assert!(std::env::var(url_var).is_ok(), "{url_var} is not set; run scripts/test-db.sh");
        let url = format!("${{env:{url_var}}}");
        for (name, ro, protected) in [("c", false, false), ("prod-c", false, true), ("ro", true, false)] {
            let conn = json!({ "driver": driver, "url": url, "read_only": ro, "protected": protected });
            std::fs::write(cfg.join("connections").join(format!("{name}.json")), conn.to_string()).unwrap();
        }
        Fixture { dir, driver, _env: env }
    }

    fn file(&self, name: &str, sql: &str) -> String {
        let p = self.dir.path().join(name);
        std::fs::write(&p, sql).unwrap();
        p.display().to_string()
    }

    /// Runs the CLI; returns the exit code and stdout.
    fn go(&self, args: &[&str]) -> (u8, String) {
        let mut a = vec!["siesta".to_string()];
        a.extend(args.iter().map(|s| s.to_string()));
        let mut out = vec![];
        let code = siesta_cli::run_with(a, &mut out);
        (code, String::from_utf8(out).unwrap())
    }

    fn json(&self, args: &[&str]) -> (u8, Value) {
        let (code, out) = self.go(args);
        (code, serde_json::from_str(&out).unwrap_or_else(|e| panic!("not JSON ({e}): {out}")))
    }
}

fn scenario(f: &Fixture, sql_error_state: &str) {
    // A person's CLI: run from a Claude Code shell, the agent rules would answer instead.
    unsafe { std::env::remove_var("CLAUDECODE") };
    fn with<'a>(a: &[&'a str]) -> Vec<&'a str> {
        [a, &["--output", "json"]].concat()
    }

    // connections: masked, with a protected flag.
    let (code, v) = f.json(&["connections", "--output", "json"]);
    assert_eq!(code, 0);
    let names: Vec<_> = v.as_array().unwrap().iter().map(|c| (c["name"].as_str().unwrap(), c["protected"].as_bool().unwrap())).collect();
    assert_eq!(names, [("c", false), ("prod-c", true), ("ro", false)]);
    assert!(!v.to_string().contains("siesta:siesta@"), "password leaked: {v}");
    let (code, v) = f.json(&["connections", "test", "c", "--output", "json"]);
    assert_eq!((code, v["ok"].as_bool()), (0, Some(true)), "{v}");
    assert!(!v["server"].as_str().unwrap().is_empty());
    let (code, v) = f.json(&["connections", "test", "nope", "--output", "json"]);
    assert_eq!((code, v["error"]["code"].as_str()), (3, Some("unknown_connection")));

    // exec: several statements -> an array; rows_affected, columns, NULL.
    let (code, v) = f.json(&with(&[
        "exec", "-c", "c",
        "DROP TABLE IF EXISTS siesta_cli_t; CREATE TABLE siesta_cli_t (id INT PRIMARY KEY, name VARCHAR(20)); \
         INSERT INTO siesta_cli_t VALUES (1,'a'),(2,'b'),(3,'c'),(4,'d'),(5,NULL);",
    ]));
    assert_eq!(code, 0, "{v}");
    let items = v.as_array().unwrap();
    assert_eq!(items.len(), 3);
    assert_eq!(items[2]["rows_affected"], 5);
    assert_eq!(items[2]["schema"], "siesta.run/v1");
    assert!(items[2]["file"].is_null() && items[2]["statement"]["line"].is_u64());

    let (code, v) = f.json(&with(&["exec", "-c", "c", "SELECT id, name FROM siesta_cli_t ORDER BY id"]));
    assert_eq!(code, 0);
    assert_eq!(v["rows"][4], json!([5, null]));
    assert_eq!(v["rows"].as_array().unwrap().len(), 5);
    assert_eq!((v["rows_truncated"].as_bool(), v["columns"][0]["name"].as_str(), v["connection"].as_str()), (Some(false), Some("id"), Some("c")));
    assert!(v["rows_affected"].is_null());

    // --max-rows cuts and says so.
    let (_, v) = f.json(&with(&["exec", "-c", "c", "--max-rows", "2", "SELECT id FROM siesta_cli_t ORDER BY id"]));
    assert_eq!((v["rows"].as_array().unwrap().len(), v["rows_truncated"].as_bool()), (2, Some(true)));

    // jsonl: one object per line; csv: header + rows, NULL empty; table: NULL as text.
    let (code, out) = f.go(&["exec", "-c", "c", "--output", "jsonl", "SELECT 1; SELECT 2"]);
    assert_eq!((code, out.lines().count()), (0, 2));
    let (_, out) = f.go(&["exec", "-c", "c", "--output", "csv", "SELECT id, name FROM siesta_cli_t WHERE id >= 4 ORDER BY id"]);
    assert_eq!(out, "id,name\n4,d\n5,\n");
    let (_, out) = f.go(&["exec", "-c", "c", "--output", "table", "SELECT id, name FROM siesta_cli_t WHERE id >= 4 ORDER BY id"]);
    assert!(out.contains("5  | NULL") && out.contains("(2 rows,"), "{out}");

    // SQL error: 5 with sqlstate; a later statement does not run.
    let (code, v) = f.json(&with(&["exec", "-c", "c", "SELECT * FROM siesta_cli_nope; SELECT 1"]));
    assert_eq!(code, 5);
    assert_eq!(v["error"]["sqlstate"], sql_error_state, "{v}");
    assert!(!v.is_array(), "the second statement must not run: {v}");

    // Refusal: every non-read statement on a protected connection, 4 and nothing runs; --yes does not help without a terminal.
    let (code, v) = f.json(&with(&["exec", "-c", "prod-c", "DELETE FROM siesta_cli_t"]));
    assert_eq!((code, v["error"]["code"].as_str()), (4, Some("confirmation_required")));
    let (code, v) = f.json(&with(&["exec", "-c", "prod-c", "UPDATE siesta_cli_t SET name = 'y'"]));
    assert_eq!((code, v["error"]["code"].as_str()), (4, Some("confirmation_required")));
    // Reads on protected run without --yes.
    let (code, v) = f.json(&with(&["exec", "-c", "prod-c", "SELECT 1"]));
    assert_eq!(code, 0, "{v}");
    let (_, v) = f.json(&with(&["exec", "-c", "c", "SELECT count(*) AS n FROM siesta_cli_t"]));
    assert_eq!(v["rows"][0][0], 5);
    // `--yes` does not unlock protected without a terminal (an agent's shell, a script): nothing runs.
    let (code, v) = f.json(&with(&["exec", "-c", "prod-c", "--yes", "DELETE FROM siesta_cli_t WHERE id = 5"]));
    assert_eq!((code, v["error"]["code"].as_str()), (4, Some("protected_needs_terminal")), "{v}");
    let (_, v) = f.json(&with(&["exec", "-c", "c", "SELECT count(*) AS n FROM siesta_cli_t"]));
    assert_eq!(v["rows"][0][0], 5);
    let (code, v) = f.json(&with(&["exec", "-c", "c", "DELETE FROM siesta_cli_t WHERE id = 5"]));
    assert_eq!((code, v["rows_affected"].as_u64()), (0, Some(1)));
    let (code, v) = f.json(&with(&["exec", "-c", "c", "UPDATE siesta_cli_t SET name = 'z'"]));
    assert_eq!((code, v["rows_affected"].as_u64()), (0, Some(4)));
    // A batch is refused before anything runs.
    let (code, _) = f.json(&with(&["exec", "-c", "prod-c", "INSERT INTO siesta_cli_t VALUES (9, 'x'); TRUNCATE siesta_cli_t"]));
    assert_eq!(code, 4);
    let (_, v) = f.json(&with(&["exec", "-c", "c", "SELECT count(*) FROM siesta_cli_t"]));
    assert_eq!(v["rows"][0][0], 4);

    // read-only: siesta refuses any write itself (4), reads work; flag and config alike.
    let (code, v) = f.json(&with(&["exec", "-c", "c", "--read-only", "INSERT INTO siesta_cli_t VALUES (7, 'q')"]));
    assert_eq!((code, v["error"]["code"].as_str()), (4, Some("read_only_refused")), "{v}");
    let (code, v) = f.json(&with(&["exec", "-c", "ro", "INSERT INTO siesta_cli_t VALUES (7, 'q')"]));
    assert_eq!((code, v["error"]["code"].as_str()), (4, Some("read_only_refused")), "{v}");
    // The whole batch is checked first: the leading SELECT does not run either.
    let (code, v) = f.json(&with(&["exec", "-c", "ro", "SELECT 1; DROP TABLE siesta_cli_t"]));
    assert_eq!((code, v["error"]["code"].as_str()), (4, Some("read_only_refused")), "{v}");
    let (code, _) = f.json(&with(&["exec", "-c", "ro", "SELECT 1"]));
    assert_eq!(code, 0);
    // Switching the session to read-write is refused by siesta itself: exit 4, nothing sent.
    let (code, v) = f.json(&with(&["exec", "-c", "ro", "START TRANSACTION READ WRITE; DELETE FROM siesta_cli_t WHERE id = 1"]));
    assert_eq!(code, 4, "{v}");
    assert!(v["error"]["message"].as_str().unwrap().contains("not a security boundary"), "{v}");
    let (_, v) = f.json(&with(&["exec", "-c", "c", "SELECT count(*) FROM siesta_cli_t"]));
    assert_eq!(v["rows"][0][0], 4);

    // run: @connection, @name, :LINE, #N, whole file, @confirm.
    let file = f.file(
        "q.sql",
        "-- @connection c\n\n-- @name first\nSELECT id FROM siesta_cli_t WHERE id = 1;\n\n-- @name second\nSELECT\n  id FROM siesta_cli_t WHERE id = 2;\n\n-- @confirm\nUPDATE siesta_cli_t SET name = 'k' WHERE id = 1;\n",
    );
    let (code, v) = f.json(&with(&["run", &file, "second"]));
    assert_eq!((code, v["rows"][0][0].clone(), v["statement"].clone()), (0, json!(2), json!({"name": "second", "line": 7})), "{v}");
    assert_eq!(v["file"], file.as_str());
    let (_, v) = f.json(&with(&["run", &file, ":4"]));
    assert_eq!(v["rows"][0][0], 1);
    let (_, v) = f.json(&with(&["run", &file, ":8"]));
    assert_eq!(v["rows"][0][0], 2);
    let (code, v) = f.json(&with(&["run", &file, "#1", "@second"]));
    assert_eq!((code, v.as_array().map(Vec::len)), (0, Some(2)));
    let (code, v) = f.json(&with(&["run", &file, "#3"]));
    assert_eq!((code, v["error"]["code"].as_str()), (4, Some("confirmation_required")), "{v}");
    let (code, v) = f.json(&with(&["run", &file, "--yes", "#3"]));
    assert_eq!((code, v["rows_affected"].as_u64()), (0, Some(1)));
    let (code, _) = f.json(&with(&["run", &file]));
    assert_eq!(code, 4, "whole file includes the @confirm statement");
    let (code, v) = f.json(&with(&["run", &file, "-c", "nope", "#1"]));
    assert_eq!((code, v["error"]["code"].as_str()), (3, Some("unknown_connection")));
    let (code, v) = f.json(&with(&["run", &file, "nothere"]));
    assert_eq!((code, v["error"]["code"].as_str()), (3, Some("statement_not_found")));

    // list.
    let (_, v) = f.json(&["list", &file, "--output", "json"]);
    let rows = v.as_array().unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!((rows[1]["name"].as_str(), rows[1]["line"].as_u64()), (Some("second"), Some(7)));

    // schema: all tables, one table, DDL, unknown table.
    let (code, v) = f.json(&["schema", "-c", "c", "--output", "json"]);
    assert_eq!(code, 0);
    assert!(v.to_string().contains("siesta_cli_t"));
    let (code, v) = f.json(&["schema", "-c", "c", "siesta_cli_t", "--output", "json"]);
    assert_eq!(code, 0);
    let cols: Vec<_> = v["table"]["columns"].as_array().unwrap().iter().map(|c| (c["name"].as_str().unwrap(), c["primary_key"].as_bool().unwrap(), c["nullable"].as_bool().unwrap())).collect();
    assert_eq!(cols, [("id", true, false), ("name", false, true)]);
    let (code, v) = f.json(&["schema", "-c", "c", "siesta_cli_t", "--ddl", "--output", "json"]);
    assert_eq!(code, 0);
    assert!(v["table"]["ddl"].as_str().unwrap().to_uppercase().contains("CREATE TABLE"));
    let (_, out) = f.go(&["schema", "-c", "c", "siesta_cli_t", "--output", "table"]);
    assert!(out.contains("siesta_cli_t (table)") && out.contains("PRIMARY KEY"), "{out}");
    let (code, v) = f.json(&["schema", "-c", "c", "siesta_cli_zzz", "--output", "json"]);
    assert_eq!((code, v["error"]["code"].as_str()), (3, Some("table_not_found")));

    // History: what ran is recorded as `cli` (a file's statements with its path, `exec` without
    // one); what was refused before running is not.
    let store = db_exec::history::Store::open(&f.dir.path().join("data")).unwrap();
    let entries = store.list();
    assert!(!entries.is_empty() && entries.iter().all(|e| e.source == "cli"), "{entries:?}");
    assert!(entries.iter().any(|e| e.file == file && e.line == 7));
    assert!(entries.iter().any(|e| e.file.is_empty() && e.connection == "c"));
    assert!(entries.iter().all(|e| e.connection != "nope"));

    f.json(&with(&["exec", "-c", "c", "DROP TABLE siesta_cli_t"]));
    let _ = f.driver;
}

/// `connections databases`, `-d`, and `-- @database` (flag wins over the directive).
fn databases_scenario(f: &Fixture, current: &str) {
    let (code, v) = f.json(&["connections", "databases", "c", "--output", "json"]);
    assert_eq!(code, 0, "{v}");
    let names: Vec<&str> = v.as_array().unwrap().iter().map(|d| d["name"].as_str().unwrap()).collect();
    assert!(names.contains(&"siesta") && names.contains(&"siesta_b"), "{names:?}");
    let (code, v) = f.json(&["connections", "databases", "nope", "--output", "json"]);
    assert_eq!((code, v["error"]["code"].as_str()), (3, Some("unknown_connection")));

    let db_of = |args: &[&str]| {
        let (code, v) = f.json(&[args, &["--output", "json"]].concat());
        assert_eq!(code, 0, "{v}");
        (v["rows"][0][0].as_str().unwrap().to_string(), v["database"].as_str().map(String::from))
    };
    assert_eq!(db_of(&["exec", "-c", "c", current]), ("siesta".into(), None));
    assert_eq!(db_of(&["exec", "-c", "c", "-d", "siesta_b", current]), ("siesta_b".into(), Some("siesta_b".into())));
    let file = f.file("d.sql", &format!("-- @connection c\n-- @database siesta_b\n{current};\n"));
    assert_eq!(db_of(&["run", &file]), ("siesta_b".into(), Some("siesta_b".into())));
    assert_eq!(db_of(&["run", &file, "-d", "siesta"]), ("siesta".into(), Some("siesta".into())));
    let (code, v) = f.json(&["schema", "-c", "c", "-d", "siesta_b", "--output", "json"]);
    assert_eq!(code, 0, "{v}");
}

#[test]
#[ignore = "needs docker: scripts/test-db.sh"]
fn postgres() {
    let f = Fixture::new("postgres", "SIESTA_TEST_PG_URL");
    scenario(&f, "42P01");
    databases_scenario(&f, "SELECT current_database()");
    // JSON / JSONB are nested values, not strings.
    let (code, v) = f.json(&["exec", "-c", "c", "SELECT '{\"a\": [1, {\"b\": null}]}'::jsonb AS j, 1.50::numeric AS n", "--output", "json"]);
    assert_eq!(code, 0);
    assert_eq!(v["rows"][0], json!([{"a": [1, {"b": null}]}, "1.50"]));
    assert_eq!(v["columns"][0]["type"], "jsonb");
}

/// An agent's read on protected runs in a read-only session: a function that writes inside a SELECT
/// fails on the server (the text check sees only "SELECT"); an UPDATE is refused before anything runs.
#[test]
#[ignore = "needs docker: scripts/test-db.sh"]
fn agent_reads_on_protected_cannot_write_through_functions() {
    let f = Fixture::new("postgres", "SIESTA_TEST_PG_URL");
    for sql in [
        "DROP TABLE IF EXISTS siesta_canary CASCADE",
        "CREATE TABLE siesta_canary(v int)",
        "INSERT INTO siesta_canary VALUES (1)",
        "CREATE OR REPLACE FUNCTION siesta_purge() RETURNS int LANGUAGE sql AS 'DELETE FROM siesta_canary RETURNING 1'",
    ] {
        assert_eq!(f.go(&["exec", "-c", "c", sql]).0, 0, "{sql}");
    }
    unsafe { std::env::set_var("SIESTA_MCP", "1") };
    let purge = f.json(&["exec", "-c", "prod-c", "SELECT siesta_purge()", "--output", "json"]);
    let update = f.json(&["exec", "-c", "prod-c", "UPDATE siesta_canary SET v = 2 WHERE v = 1", "--output", "json"]);
    unsafe { std::env::remove_var("SIESTA_MCP") };
    assert_eq!(purge.0, 5, "{}", purge.1);
    assert_eq!(purge.1["error"]["sqlstate"], "25006", "{}", purge.1);
    assert_eq!((update.0, &update.1["error"]["code"]), (4, &json!("protected_refused")), "{}", update.1);
    let (_, left) = f.json(&["exec", "-c", "c", "SELECT count(*) AS n, sum(v) AS s FROM siesta_canary", "--output", "json"]);
    assert_eq!(left["rows"][0], json!([1, 1]), "{left}");
    f.go(&["exec", "-c", "c", "DROP TABLE siesta_canary CASCADE"]);
}

/// An agent on protected cannot lift the statement timeout: its `SET` is refused (4), and a
/// `set_config` that hides the name from the text check is undone before the next statement.
#[test]
#[ignore = "needs docker: scripts/test-db.sh"]
fn agent_on_protected_cannot_lift_the_statement_timeout() {
    let f = Fixture::new("postgres", "SIESTA_TEST_PG_URL");
    std::fs::write(f.dir.path().join("config/settings.json"), r#"{"run": {"protected_statement_timeout_ms": 1500}}"#).unwrap();
    unsafe { std::env::set_var("SIESTA_MCP", "1") };
    let set = f.json(&["exec", "-c", "prod-c", "SET statement_timeout = 0", "--output", "json"]);
    let lift = f.file("lift.sql", "SELECT set_config(name, '0', false) FROM pg_settings WHERE name LIKE 'statement_t%';\nSELECT pg_sleep(3);");
    let started = std::time::Instant::now();
    let slept = f.json(&["run", &lift, "-c", "prod-c", "--output", "json"]);
    unsafe { std::env::remove_var("SIESTA_MCP") };
    assert_eq!((set.0, &set.1["error"]["code"]), (4, &json!("protected_refused")), "{}", set.1);
    assert!(set.1["error"]["message"].as_str().unwrap().contains("statement timeout"), "{}", set.1);
    assert!(started.elapsed() < std::time::Duration::from_millis(2900), "took {:?}", started.elapsed());
    assert_eq!(slept.1.as_array().map(|a| a[1]["error"]["sqlstate"].clone()), Some(json!("57014")), "{}", slept.1);
}

/// A connection's own `statement_timeout_ms` replaces the settings' value: shorter than the protected
/// default it cancels at once; `0` lifts the bound (a long statement completes), and the agent still
/// cannot change it with `SET`.
#[test]
#[ignore = "needs docker: scripts/test-db.sh"]
fn connection_statement_timeout_replaces_the_settings_one() {
    let f = Fixture::new("postgres", "SIESTA_TEST_PG_URL");
    for (name, ms) in [("t-1500", 1500), ("t-0", 0)] {
        let conn = json!({ "driver": "postgres", "url": "${env:SIESTA_TEST_PG_URL}", "protected": true, "statement_timeout_ms": ms });
        std::fs::write(f.dir.path().join("config/connections").join(format!("{name}.json")), conn.to_string()).unwrap();
    }
    unsafe { std::env::set_var("SIESTA_MCP", "1") };
    let t = std::time::Instant::now();
    let cut = f.json(&["exec", "-c", "t-1500", "SELECT pg_sleep(3)", "--output", "json"]);
    let cut_after = t.elapsed();
    let t = std::time::Instant::now();
    let done = f.json(&["exec", "-c", "t-0", "SELECT pg_sleep(2)", "--output", "json"]);
    let done_after = t.elapsed();
    let set = f.json(&["exec", "-c", "t-0", "SET statement_timeout = 5000", "--output", "json"]);
    let set_cfg = f.json(&["exec", "-c", "t-0", "SELECT set_config('statement_timeout', '5000', false)", "--output", "json"]);
    let show = f.json(&["exec", "-c", "t-0", "SHOW statement_timeout", "--output", "json"]);
    unsafe { std::env::remove_var("SIESTA_MCP") };
    assert_eq!(cut.1["error"]["sqlstate"], "57014", "{}", cut.1);
    assert!(cut_after > std::time::Duration::from_millis(1400) && cut_after < std::time::Duration::from_millis(2900), "took {cut_after:?}");
    assert_eq!(done.0, 0, "{}", done.1);
    assert!(done_after >= std::time::Duration::from_millis(1900), "took {done_after:?}");
    assert_eq!((set.0, &set.1["error"]["code"]), (4, &json!("protected_refused")), "{}", set.1);
    assert_eq!((set_cfg.0, &set_cfg.1["error"]["code"]), (4, &json!("protected_refused")), "{}", set_cfg.1);
    assert_eq!(show.1["rows"][0], json!(["0"]), "{}", show.1);
}

#[test]
#[ignore = "needs docker: scripts/test-db.sh"]
fn wrong_driver_fails_fast_with_exit_2() {
    // MySQL driver on the Postgres port: nobody speaks first, so only the connect timeout ends it.
    let f = Fixture::new("mysql", "SIESTA_TEST_PG_URL");
    std::fs::write(f.dir.path().join("config/settings.json"), r#"{"run": {"connect_timeout_ms": 1500}}"#).unwrap();
    let t = std::time::Instant::now();
    let (code, v) = f.json(&["connections", "test", "c", "--output", "json"]);
    assert!(t.elapsed() < std::time::Duration::from_secs(5), "took {:?}", t.elapsed());
    assert_eq!(code, 2, "{v}");
    let pg = db_conn::parse_url(&std::env::var("SIESTA_TEST_PG_URL").unwrap()).unwrap();
    let expected = format!("No response from {}:{} within 1.5 s", pg.host, pg.port.unwrap_or(5432));
    assert!(v.to_string().contains(&expected), "{v}");
}

/// SIGINT (sent to this test process, where the CLI runs) cancels the statement on the server
/// and stops the run: the second statement never runs (one object, not an array).
/// MySQL's SLEEP may return 1 on KILL QUERY instead of failing, so no sqlstate there.
fn signal_cancels(f: &Fixture, sleep: &str, sqlstate: Option<&str>) {
    let pid = std::process::id().to_string();
    let kill = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(1500));
        std::process::Command::new("kill").args(["-INT", &pid]).status().unwrap();
    });
    let t = std::time::Instant::now();
    let (code, v) = f.json(&["exec", "-c", "c", "--output", "json", &format!("{sleep}; SELECT 1")]);
    kill.join().unwrap();
    assert!(t.elapsed() < std::time::Duration::from_secs(6), "took {:?}", t.elapsed());
    assert!(v.is_object(), "{v}");
    if let Some(state) = sqlstate {
        assert_eq!((code, v["error"]["sqlstate"].as_str()), (5, Some(state)), "{v}");
    }
}

#[test]
#[ignore = "needs docker: scripts/test-db.sh"]
fn signal_cancels_the_statement() {
    signal_cancels(&Fixture::new("postgres", "SIESTA_TEST_PG_URL"), "SELECT pg_sleep(10)", Some("57014"));
    signal_cancels(&Fixture::new("mysql", "SIESTA_TEST_MYSQL_URL"), "SELECT SLEEP(10)", None);
}

#[test]
#[ignore = "needs docker: scripts/test-db.sh"]
fn mysql_agent_read_only_parameterized_show_and_date() {
    let f = Fixture::new("mysql", "SIESTA_TEST_MYSQL_URL");
    let table = format!("siesta_show_test_{}", std::process::id());
    let setup = |sql: &str| f.json(&["exec", "-c", "c", "--output", "json", sql]);
    assert_eq!(setup(&format!("CREATE TABLE {table}(id INT)")).0, 0);
    let sql = "SHOW TABLES LIKE :p; SHOW VARIABLES LIKE :'v'; SELECT DATE :'d' AS d, :label AS label";
    unsafe { std::env::set_var("SIESTA_MCP", "1") };
    let results = ["c", "ro", "prod-c"].map(|name| {
        f.json(&["exec", "-c", name, "--output", "json", "--param", &format!("p={table}"), "--param", "v=version",
            "--param", "d=2026-12-13", "--param", "label=O'Brien", sql])
    });
    unsafe { std::env::remove_var("SIESTA_MCP") };
    assert_eq!(setup(&format!("DROP TABLE {table}")).0, 0);
    for (code, items) in results {
        assert_eq!(code, 0, "{items}");
        assert_eq!(items[0]["rows"], json!([[table]]));
        assert_eq!(items[1]["rows"][0][0], "version");
        assert_eq!(items[2]["rows"], json!([["2026-12-13", "O'Brien"]]));
    }
}

#[test]
#[ignore = "needs docker: scripts/test-db.sh"]
fn mysql_agent_read_only() {
    let f = Fixture::new("mysql", "SIESTA_TEST_MYSQL_URL");
    let exec = |conn: &str, sql: &str| f.json(&["exec", "-c", conn, "--output", "json", sql]);
    let table = format!("siesta_read_test_{}", std::process::id());
    let update = format!("UPDATE {table} SET n = 2 WHERE n = 1");
    let select = format!("SELECT n FROM {table}");
    assert_eq!(exec("c", &format!("CREATE TABLE {table}(n INT)")).0, 0);
    assert_eq!(exec("c", &format!("INSERT INTO {table} VALUES (1)")).0, 0);
    let file = f.file("report.sql", &format!("-- @connection ro\n{update};"));
    unsafe { std::env::set_var("SIESTA_MCP", "1") };
    let read = exec("ro", &format!("{select}; {select}"));
    let param = f.json(&["exec", "-c", "ro", "--output", "json", "--param", "label=O'Brien; 🐬", "SELECT :label AS label"]);
    let refused = [
        exec("ro", &update),
        exec("ro", &format!("{select}; {update}")),
        exec("ro", "START TRANSACTION"),
        f.json(&["run", &file, "--output", "json"]),
    ];
    let protected = exec("prod-c", &update);
    unsafe { std::env::remove_var("SIESTA_MCP") };
    // Separate sessions, same DB credentials. First check the row, then prove a write
    // is possible on the ordinary connection, independently of the refusal messages.
    let after = exec("c", &select);
    let control = exec("c", &update);
    let changed = exec("c", &select);
    assert_eq!(exec("c", &format!("DROP TABLE {table}")).0, 0);
    assert_eq!(read.0, 0, "{read:?}");
    assert_eq!(read.1[1]["rows"], json!([[1]]));
    assert_eq!(param.1["rows"], json!([["O'Brien; 🐬"]]), "{param:?}");
    for (code, result) in refused {
        assert_eq!((code, &result["error"]["code"]), (4, &json!("read_only_refused")), "{result}");
    }
    assert_eq!((protected.0, &protected.1["error"]["code"]), (4, &json!("protected_refused")));
    assert_eq!(after.1["rows"], json!([[1]]));
    assert_eq!(control.0, 0);
    assert_eq!(changed.1["rows"], json!([[2]]));
}

#[test]
#[ignore = "needs docker: scripts/test-db.sh"]
fn mysql() {
    let f = Fixture::new("mysql", "SIESTA_TEST_MYSQL_URL");
    scenario(&f, "42S02");
    databases_scenario(&f, "SELECT DATABASE()");
}

#[test]
#[ignore = "needs docker: scripts/test-db.sh"]
fn mariadb_json_column_is_nested_json() {
    let f = Fixture::new("mysql", "SIESTA_TEST_MYSQL_URL");
    let (code, v) = f.json(&[
        "exec", "-c", "c", "--output", "json",
        "DROP TABLE IF EXISTS siesta_cli_json; CREATE TABLE siesta_cli_json (id INT, doc JSON); \
         INSERT INTO siesta_cli_json VALUES (1, '{\"a\": [1, {\"b\": null}]}'); SELECT doc, CAST(0xDEAD AS BINARY) AS bin FROM siesta_cli_json; \
         DROP TABLE siesta_cli_json",
    ]);
    assert_eq!(code, 0, "{v}");
    let sel = &v.as_array().unwrap()[3];
    assert_eq!(sel["rows"][0][0], json!({"a": [1, {"b": null}]}), "{sel}");
    assert_eq!(sel["rows"][0][1], "dead", "real binary stays bytes: {sel}");
}
