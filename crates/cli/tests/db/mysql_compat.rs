//! Compare agent reads with native MySQL syntax on the same server. Some results (e.g.
//! zero dates) also need an independent expectation, as both protocols can decode them wrong.
use super::{Fixture, Value, json};
use std::ffi::OsString;

struct Agent(Option<OsString>, Option<OsString>);

impl Agent {
    // The fixture holds ENV. Isolate downloads and restore the environment even on a failed test.
    fn new(f: &Fixture) -> Self {
        let old = Self(std::env::var_os("SIESTA_MCP"), std::env::var_os("HOME"));
        unsafe {
            std::env::set_var("SIESTA_MCP", "1");
            std::env::set_var("HOME", f.dir.path());
        }
        old
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        for (key, value) in [("SIESTA_MCP", &self.0), ("HOME", &self.1)] {
            unsafe {
                match value {
                    Some(v) => std::env::set_var(key, v),
                    None => std::env::remove_var(key),
                }
            }
        }
    }
}

fn query(f: &Fixture, conn: &str, sql: &str, params: &[&str]) -> Value {
    let mut args = vec!["exec", "-c", conn, "--output", "json", sql];
    for p in params {
        args.extend(["--param", p]);
    }
    let (code, v) = f.json(&args);
    assert_eq!(code, 0, "{conn}, {sql}: {v}");
    v
}

fn check_read_and_export(f: &Fixture, sql: &str, params: &[&str], expected: Value) {
    let result = query(f, "ro", sql, params);
    let columns = result["columns"].as_array().unwrap();
    let values = result["rows"][0].as_array().unwrap();
    assert_eq!(
        columns.len(),
        expected.as_object().unwrap().len(),
        "{result}"
    );
    for (column, value) in columns.iter().zip(values) {
        assert_eq!(
            Some(value),
            expected.get(column["name"].as_str().unwrap()),
            "{result}"
        );
    }
    let mut args = vec!["export", "-c", "ro", "--format", "json", "--sql", sql];
    for p in params {
        args.extend(["--param", p]);
    }
    let (code, rows) = f.json(&args);
    assert_eq!(code, 0, "{rows}");
    assert_eq!(rows, json!([expected]));
}

#[test]
#[ignore = "needs docker: scripts/test-db.sh"]
fn use_changes_the_database_for_identical_prepared_reads() {
    let f = Fixture::new("mysql", "SIESTA_TEST_MYSQL_URL");
    let _agent = Agent::new(&f);
    let read = "SELECT DATABASE() AS db, :x AS v";
    let sql = format!("{read}; USE information_schema; {read}; USE siesta; {read}");
    let batch = query(&f, "c", &sql, &["x=foo"]);
    assert_eq!(batch[0]["rows"], json!([["siesta", "foo"]]));
    assert_eq!(batch[2]["rows"], json!([["information_schema", "foo"]]));
    assert_eq!(batch[4]["rows"], batch[0]["rows"]);
}

#[test]
#[ignore = "needs docker: scripts/test-db.sh"]
fn adjacent_strings_are_concatenated_before_aliasing() {
    let f = Fixture::new("mysql", "SIESTA_TEST_MYSQL_URL");
    let _agent = Agent::new(&f);
    let simple = query(&f, "ro", "SELECT :x 'tail'", &["x=foo"]);
    assert_eq!(simple["rows"], json!([["footail"]]));
    check_read_and_export(
        &f,
        "SELECT :x 'tail' AS a, 'head' /* gap */ :x AS b, :x :'y' AS c, 'a' :x 'z' AS d",
        &["x=foo", "y=012"],
        json!({"a":"footail","b":"headfoo","c":"foo012","d":"afooz"}),
    );
    check_read_and_export(
        &f,
        "SELECT :x '🐬' AS label",
        &["x=O'Brien\\"],
        json!({"label":"O'Brien\\🐬"}),
    );
}

#[test]
#[ignore = "needs docker: scripts/test-db.sh"]
fn literal_only_separator_and_json_paths() {
    let f = Fixture::new("mysql", "SIESTA_TEST_MYSQL_URL");
    let _agent = Agent::new(&f);
    let sql = "SELECT GROUP_CONCAT(v ORDER BY v SEPARATOR /* gap */ :sep) AS names FROM (SELECT 'a' AS v UNION ALL SELECT 'b') t";
    check_read_and_export(&f, sql, &["sep=|"], json!({"names":"a|b"}));
    check_read_and_export(&f, sql, &["sep='"], json!({"names":"a'b"}));
    let version = query(&f, "ro", "SELECT VERSION()", &[]);
    if !version["rows"][0][0].as_str().unwrap().contains("MariaDB") {
        let json = "SELECT doc->>:path AS label, JSON_UNQUOTE(doc-> /* gap */ :'path') AS again FROM (SELECT JSON_OBJECT('a','one') AS doc) t";
        check_read_and_export(
            &f,
            json,
            &["path=$.a"],
            json!({"label":"one","again":"one"}),
        );
    }
}

#[test]
#[ignore = "needs docker: scripts/test-db.sh"]
fn derived_parameters_and_arithmetic_have_stable_names() {
    let f = Fixture::new("mysql", "SIESTA_TEST_MYSQL_URL");
    let _agent = Agent::new(&f);
    check_read_and_export(
        &f,
        "SELECT * FROM (SELECT :x, :'y', :token AS label) AS r",
        &["x=foo", "y=bar", "token=abc"],
        json!({"x":"foo","y":"bar","label":"abc"}),
    );
    check_read_and_export(
        &f,
        "SELECT * FROM (SELECT :x, :X, :x, 'named' AS x, 'taken' AS `x_2`) AS r",
        &["x=foo", "X=bar"],
        json!({"x_3":"foo","X_4":"bar","x_5":"foo","x":"named","x_2":"taken"}),
    );
    let sql = "SELECT price * qty AS total, :x FROM (SELECT 2 AS price, 3 AS qty) t";
    check_read_and_export(&f, sql, &["x=abc"], json!({"total":6,"x":"abc"}));
    let (code, csv) = f.go(&[
        "export", "-c", "ro", "--format", "csv", "--sql", sql, "--param", "x=longer",
    ]);
    assert_eq!(code, 0, "{csv}");
    assert_eq!(csv.lines().collect::<Vec<_>>(), ["total,x", "6,longer"]);
}

#[test]
#[ignore = "needs docker: scripts/test-db.sh"]
fn strings_keep_their_type_in_expressions_and_exports() {
    let f = Fixture::new("mysql", "SIESTA_TEST_MYSQL_URL");
    let _agent = Agent::new(&f);
    let sql = "SELECT IFNULL(n, :x) AS v FROM (SELECT 10 AS n UNION ALL SELECT NULL) t ORDER BY n";
    let literal = query(&f, "c", &sql.replace(":x", "'no number'"), &[]);
    for conn in ["c", "ro", "prod-c"] {
        let result = query(&f, conn, sql, &["x=no number"]);
        assert_eq!(result["rows"], json!([["no number"], ["10"]]));
        assert_eq!(result["columns"], literal["columns"]);
        let derived = "SELECT a, CONCAT(a, 'b') AS b FROM (SELECT :x AS a) t";
        let native = query(&f, conn, &derived.replace(":x", "'Alice'"), &[]);
        let bound = query(&f, conn, derived, &["x=Alice"]);
        assert_eq!(bound["columns"], native["columns"]);
        assert_eq!(bound["rows"], native["rows"]);
        let empty = "SELECT :x AS label, BINARY :x AS bytes FROM (SELECT 1 AS n) t WHERE n = 0";
        let native = query(&f, conn, &empty.replace(":x", "'Alice'"), &[]);
        let bound = query(&f, conn, empty, &["x=Alice"]);
        assert_eq!(bound["columns"], native["columns"]);
        assert_eq!(bound["rows"], json!([]));
        let expr = "SELECT COALESCE(NULL,:x) AS v, CASE WHEN 1 THEN :x END AS w, IFNULL(NULL,:'y') AS z, :n AS n LIMIT :n";
        for x in ["Осінь 🐬", "O'Brien", "", "0123x"] {
            let r = query(&f, conn, expr, &[&format!("x={x}"), "y=001", "n=1"]);
            assert_eq!(r["rows"], json!([[x, x, "001", 1]]));
        }
    }
    let export = |fmt| {
        f.go(&[
            "export",
            "-c",
            "ro",
            "--format",
            fmt,
            "--sql",
            sql,
            "--param",
            "x=no number",
        ])
    };
    let (code, csv) = export("csv");
    assert_eq!(code, 0, "{csv}");
    assert_eq!(csv.lines().collect::<Vec<_>>(), ["v", "no number", "10"]);
    let (code, data) = export("json");
    assert_eq!(code, 0, "{data}");
    assert_eq!(
        serde_json::from_str::<Value>(&data).unwrap(),
        json!([{"v":"no number"},{"v":"10"}])
    );
}

#[test]
#[ignore = "needs docker: scripts/test-db.sh"]
fn comparisons_follow_the_column_collation() {
    let f = Fixture::new("mysql", "SIESTA_TEST_MYSQL_URL");
    let table = format!("siesta_collation_{}", std::process::id());
    query(&f, "c", &format!("CREATE TABLE {table} (label VARCHAR(20) CHARACTER SET utf8mb4 COLLATE utf8mb4_general_ci);
        INSERT INTO {table} VALUES ('Alice')"), &[]);
    let agent = Agent::new(&f);
    let sql = format!(
        "SELECT label FROM {table} WHERE label = :x AND label IN (:x,:y) AND label LIKE 'A%' ESCAPE :e"
    );
    let r = query(&f, "ro", &sql, &["x=ALICE", "y=Bob", "e=!"]);
    let coercion = query(
        &f,
        "ro",
        "SELECT COERCIBILITY(:x), COERCIBILITY('Alice')",
        &["x=Alice"],
    );
    drop(agent);
    query(&f, "c", &format!("DROP TABLE {table}"), &[]);
    assert_eq!(r["rows"], json!([["Alice"]]));
    assert_eq!(coercion["rows"][0][0], coercion["rows"][0][1]);
}

#[test]
#[ignore = "needs docker: scripts/test-db.sh"]
fn invalid_date_is_an_error_and_publishes_no_file() {
    let f = Fixture::new("mysql", "SIESTA_TEST_MYSQL_URL");
    let _agent = Agent::new(&f);
    let sql = "SELECT 1 AS v WHERE CURRENT_DATE >= DATE /* literal */ :'x'";
    for conn in ["c", "ro", "prod-c"] {
        for x in ["x=2026-02-29", "x=2025-13-01", "x=2025-01-01 11:22:33"] {
            let (code, v) = f.json(&["exec", "-c", conn, "--output", "json", "--param", x, sql]);
            assert_eq!(code, 5, "{conn} {x}: {v}");
            assert_eq!(v["error"]["code"], "sql_error");
        }
    }
    let (code, _) = f.go(&[
        "export",
        "-c",
        "ro",
        "--sql",
        sql,
        "--param",
        "x=2026-02-29",
        "--download",
        "bad.csv",
    ]);
    assert_eq!(code, 5);
    let folder = f.dir.path().join("Downloads");
    assert!(!folder.exists() || folder.read_dir().unwrap().next().is_none());
}

#[test]
#[ignore = "needs docker: scripts/test-db.sh"]
fn temporal_literals_match_server_syntax() {
    let f = Fixture::new("mysql", "SIESTA_TEST_MYSQL_URL");
    let _agent = Agent::new(&f);
    let sql = "SELECT DATE :'d' AS d, TIME :'t' AS t, TIMESTAMP :'s' AS s, DATE(:s) AS day_part";
    let expected = query(
        &f,
        "c",
        "SELECT DATE '2024-02-29' AS d, TIME '10:30:00' AS t, TIMESTAMP '2024-02-29 10:30:00' AS s, DATE('2024-02-29 10:30:00') AS day_part",
        &[],
    );
    for conn in ["c", "ro", "prod-c"] {
        let r = query(
            &f,
            conn,
            sql,
            &["d=2024-02-29", "t=10:30:00", "s=2024-02-29 10:30:00"],
        );
        assert_eq!(r["rows"], expected["rows"]);
        assert_eq!(r["columns"], expected["columns"]);
    }
}

#[test]
#[ignore = "needs docker: scripts/test-db.sh"]
fn zero_dates_and_sql_null_are_distinct() {
    let f = Fixture::new("mysql", "SIESTA_TEST_MYSQL_URL");
    let name = format!("siesta_zero_{}", std::process::id());
    query(&f, "c", &format!("SET SESSION sql_mode=''; CREATE TABLE {name} (id INT, d DATE, dt DATETIME, ts TIMESTAMP NULL);
        INSERT INTO {name} VALUES (1,NULL,NULL,NULL),(2,'0000-00-00',0,0),(3,'2024-02-29',NULL,NULL)"), &[]);
    let sql = format!("SELECT d, dt, ts, d IS NULL AS missing FROM {name} ORDER BY id");
    let manual = query(&f, "c", &sql, &[]);
    let agent = Agent::new(&f);
    let results = ["ro", "prod-c"].map(|c| query(&f, c, &sql, &[]));
    let (code, rows) = f.json(&["export", "-c", "c", "--format", "json", "--sql", &sql]);
    drop(agent);
    query(&f, "c", &format!("DROP TABLE {name}"), &[]);
    for r in results.iter().chain([&manual]) {
        assert_eq!(r["rows"][0], json!([null, null, null, 1]));
        assert_eq!(
            r["rows"][1],
            json!([
                "0000-00-00",
                "0000-00-00 00:00:00",
                "0000-00-00 00:00:00",
                0
            ])
        );
        assert_eq!(r["rows"][2][0], "2024-02-29");
    }
    assert_eq!(code, 0, "{rows}");
    assert_eq!(rows[0]["d"], Value::Null);
    assert_eq!(rows[1]["d"], "0000-00-00");
}

#[test]
#[ignore = "needs docker: scripts/test-db.sh"]
fn show_patterns_match_native_like() {
    let f = Fixture::new("mysql", "SIESTA_TEST_MYSQL_URL");
    let table = format!("siesta_pattern_{}", std::process::id());
    let upper = table.to_uppercase();
    let sensitive = query(&f, "c", "SELECT @@lower_case_table_names", &[])["rows"][0][0] == 0;
    query(&f, "c", &format!("CREATE TABLE {table} (label INT)"), &[]);
    if sensitive {
        query(&f, "c", &format!("CREATE TABLE {upper} (label INT)"), &[]);
    }
    let agent = Agent::new(&f);
    let private = query(
        &f,
        "ro",
        "SHOW TABLES LIKE :token",
        &[&format!("token={table}")],
    );
    assert!(!private["columns"].to_string().contains(&table));
    for (prefix, pattern) in [
        ("SHOW TABLES", table.as_str()),
        ("SHOW TABLES", "sièsta_pattern%"),
        ("SHOW TABLE STATUS", "no_such_table"),
        ("SHOW DATABASES", "siesta"),
        ("SHOW SCHEMAS", "siesta"),
        ("SHOW STATUS", "Ssl_version"),
        ("SHOW SESSION STATUS", "Ssl_version"),
        ("SHOW COLLATION", "utf8mb4_general_ci"),
        ("SHOW CHARACTER SET", "utf8mb4"),
        (&format!("SHOW COLUMNS FROM {table}"), "lab%"),
        (&format!("SHOW FIELDS FROM {table}"), "lab%"),
    ] {
        let native = query(&f, "ro", &format!("{prefix} LIKE '{pattern}'"), &[]);
        let bound = query(
            &f,
            "ro",
            &format!("{prefix} LIKE /* pattern */ :x"),
            &[&format!("x={pattern}")],
        );
        assert_eq!(bound["rows"], native["rows"], "{prefix} {pattern}");
        assert_eq!(bound["columns"], native["columns"], "{prefix} {pattern}");
    }
    drop(agent);
    query(&f, "c", &format!("DROP TABLE {table}"), &[]);
    if sensitive {
        query(&f, "c", &format!("DROP TABLE {upper}"), &[]);
    }
}

#[test]
#[ignore = "needs docker: scripts/test-db.sh"]
fn unknown_database_in_a_live_session_is_a_query_error() {
    let f = Fixture::new("mysql", "SIESTA_TEST_MYSQL_URL");
    std::fs::write(
        f.dir.path().join("config/settings.json"),
        r#"{"run":{"stop_on_error":false}}"#,
    )
    .unwrap();
    let _agent = Agent::new(&f);
    let sql = "SELECT CONNECTION_ID(); SHOW TABLES FROM siesta_absent_db; SELECT CONNECTION_ID()";
    let (code, v) = f.json(&["exec", "-c", "c", "--output", "json", sql]);
    assert_eq!(code, 5, "{v}");
    assert_eq!(v[1]["error"]["code"], "sql_error");
    assert_eq!(v[1]["error"]["sqlstate"], "42000");
    assert!(v[0]["rows"][0][0].is_number());
    assert_eq!(v[0]["rows"], v[2]["rows"]);
}

#[test]
#[ignore = "needs docker: scripts/test-db.sh"]
fn aliases_and_parameter_headers_are_stable_in_exports() {
    let f = Fixture::new("mysql", "SIESTA_TEST_MYSQL_URL");
    let _agent = Agent::new(&f);
    let sql = "SELECT :x, :'y', UPPER(:x), :x AS label, :token";
    let r = query(&f, "ro", sql, &["x=one", "y=two", "token=private"]);
    let names: Vec<_> = r["columns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["x", "y", "UPPER(:x)", "label", "token"]);
    let export = |fmt| {
        f.go(&[
            "export",
            "-c",
            "ro",
            "--format",
            fmt,
            "--sql",
            sql,
            "--param",
            "x=one",
            "--param",
            "y=two",
            "--param",
            "token=private",
        ])
    };
    let (code, csv) = export("csv");
    assert_eq!(code, 0, "{csv}");
    assert_eq!(csv.lines().next(), Some("x,y,UPPER(:x),label,token"));
    let (code, data) = export("json");
    assert_eq!(code, 0, "{data}");
    assert_eq!(
        serde_json::from_str::<Value>(&data).unwrap(),
        json!([{"x":"one","y":"two","UPPER(:x)":"ONE","label":"one","token":"private"}])
    );
}
