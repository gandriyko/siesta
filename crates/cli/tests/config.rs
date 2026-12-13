//! CLI behaviour that needs a config dir but no database. Every test points `SIESTA_CONFIG_DIR` and
//! `SIESTA_DATA_DIR` (where the encryption key lives) at its own temp dir (never the real
//! `~/.config/siesta` / `~/.siesta`) and holds `ENV` meanwhile.

use serde_json::Value;

static ENV: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct Env {
    dir: tempfile::TempDir,
    _guard: std::sync::MutexGuard<'static, ()>,
}

impl Env {
    /// A config dir with one file per `(name, json)` connection.
    fn new(conns: &[(&str, &str)]) -> Env {
        let guard = ENV.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("config/connections")).unwrap();
        for (n, j) in conns {
            std::fs::write(dir.path().join(format!("config/connections/{n}.json")), j).unwrap();
        }
        unsafe { std::env::set_var("SIESTA_CONFIG_DIR", dir.path().join("config")) };
        unsafe { std::env::set_var("SIESTA_DATA_DIR", dir.path().join("data")) };
        Env { dir, _guard: guard }
    }

    fn go(&self, args: &[&str]) -> (u8, Value, String) {
        let mut a = vec!["siesta".to_string()];
        a.extend(args.iter().map(|s| s.to_string()));
        let mut out = vec![];
        let code = siesta_cli::run_with(a, &mut out);
        let text = String::from_utf8(out).unwrap();
        (code, serde_json::from_str(&text).unwrap_or(Value::Null), text)
    }
}

#[test]
fn errors_map_to_exit_codes_and_json() {
    let e = Env::new(&[("dead", r#"{"driver": "postgres", "host": "127.0.0.1", "port": 1, "database": "x", "user": "u"}"#)]);
    let f = e.dir.path().join("a.sql");
    std::fs::write(&f, "SELECT 1;").unwrap();
    let file = f.to_str().unwrap();
    let code_of = |args: &[&str]| {
        let (code, v, _) = e.go(args);
        (code, v["error"]["code"].as_str().map(String::from))
    };
    let expect = |args: &[&str], code: u8, name: &str| assert_eq!(code_of(args), (code, Some(name.to_string())), "{args:?}");
    // No connection chosen, unknown connection, missing file, unknown statement: all 3.
    expect(&["run", file, "--output", "json"], 3, "no_connection");
    expect(&["run", file, "-c", "nope", "--output", "json"], 3, "unknown_connection");
    expect(&["run", "/no/such.sql", "--output", "json"], 3, "file_not_found");
    // Unreachable server: 2.
    expect(&["run", file, "-c", "dead", "--output", "json"], 2, "connection_failed");
    expect(&["run", file, "-c", "dead", "#9", "--output", "json"], 3, "statement_not_found");
    // Unclosed string: parse error.
    std::fs::write(&f, "SELECT 'abc;").unwrap();
    expect(&["run", file, "-c", "dead", "--output", "json"], 3, "parse_error");
}

#[test]
fn mysql_agent_file_operations_are_refused_before_connecting() {
    let e = Env::new(&[
        ("ordinary", r#"{"driver":"mysql","host":"127.0.0.1","port":1}"#),
        ("ro", r#"{"driver":"mysql","host":"127.0.0.1","port":1,"read_only":true}"#),
        ("prod", r#"{"driver":"mysql","host":"127.0.0.1","port":1,"protected":true}"#),
    ]);
    let sql = "(SELECT 'x' INTO OUTFILE '/tmp/f')"; // Same fixture as sql-split. No DB.
    unsafe { std::env::set_var("SIESTA_MCP", "1") };
    let results = ["ordinary", "ro", "prod"].map(|name| e.go(&["exec", "-c", name, "--output", "json", sql]));
    unsafe { std::env::remove_var("SIESTA_MCP") };
    for ((code, v, _), reason) in results.into_iter().zip(["agent_refused", "read_only_refused", "protected_refused"]) {
        assert_eq!((code, v["error"]["code"].as_str()), (4, Some(reason)), "{v}");
    }
}

#[test]
fn agent_on_protected_runs_only_reads() {
    let e = Env::new(&[("live", r#"{"driver": "postgres", "host": "127.0.0.1", "port": 1, "database": "x", "user": "u", "protected": true}"#)]);
    unsafe { std::env::set_var("SIESTA_MCP", "1") };
    let code_of = |sql: &str| {
        let (code, v, _) = e.go(&["exec", "-c", "live", "--output", "json", "--", sql]);
        (code, v["error"]["code"].as_str().map(String::from))
    };
    // Refused before connecting (4); allowed ones get as far as the dead server (2), without --yes.
    // Data the agent reads can't talk it into a change: no write passes, not even UPDATE … WHERE.
    for sql in ["DROP TABLE t", "TRUNCATE t", "DELETE FROM t WHERE id = 1", "UPDATE t SET a = 1", "UPDATE t SET a = 1 WHERE id = 1", "INSERT INTO t VALUES (1)"] {
        assert_eq!(code_of(sql), (4, Some("protected_refused".into())), "{sql}");
    }
    assert_eq!(code_of("SELECT 1"), (2, Some("connection_failed".into())));
    assert_eq!(code_of("-- @confirm\nSELECT 1"), (4, Some("confirmation_required".into())));
    unsafe { std::env::remove_var("SIESTA_MCP") };
    // A Claude Code shell is an agent too: same rules, and --yes answers nothing for it.
    unsafe { std::env::set_var("CLAUDECODE", "1") };
    assert_eq!(code_of("DELETE FROM t WHERE id = 1"), (4, Some("protected_refused".into())));
    let (code, v, _) = e.go(&["exec", "-c", "live", "--yes", "--output", "json", "--", "-- @confirm\nSELECT 1"]);
    assert_eq!((code, v["error"]["code"].as_str()), (4, Some("confirmation_required")));
    unsafe { std::env::remove_var("CLAUDECODE") };
    // A person's CLI keeps its own rule: protected writes need --yes.
    assert_eq!(code_of("UPDATE t SET a = 1 WHERE id = 1"), (4, Some("confirmation_required".into())));
}

#[test]
fn params_are_put_in_before_every_check() {
    let e = Env::new(&[("ro", r#"{"driver": "postgres", "host": "127.0.0.1", "port": 1, "database": "x", "user": "u", "read_only": true}"#), ("es", r#"{"driver": "elasticsearch", "host": "127.0.0.1", "port": 1}"#)]);
    let f = e.dir.path().join("a.sql");
    std::fs::write(&f, "-- @connection ro\n-- @name q\nSELECT * FROM t WHERE a = :a AND b = :'b';\nDELETE FROM t WHERE a = :a;\n").unwrap();
    let file = f.to_str().unwrap();
    let code_of = |args: &[&str]| {
        let mut a = args.to_vec();
        a.extend(["--output", "json"]);
        let (code, v, _) = e.go(&a);
        (code, v["error"]["code"].as_str().unwrap_or_default().to_string())
    };
    assert_eq!(code_of(&["run", file, "q", "--param", "a=1"]), (3, "missing_param".into()));
    // Values in, it gets as far as the dead server; the write is refused on read_only.
    assert_eq!(code_of(&["run", file, "q", "--param", "a=1", "--param", "b='; DROP TABLE t"]), (2, "connection_failed".into()));
    assert_eq!(code_of(&["run", file, "#2", "--param", "a=1"]), (4, "read_only_refused".into()));
    assert_eq!(code_of(&["exec", "-c", "es", "--param", "a=1", "GET /"]), (3, "params_unsupported".into()));
    assert_eq!(e.go(&["run", file, "--param", "a b=1"]).0, 3);
    let (_, v, _) = e.go(&["list", file, "--output", "json"]);
    assert_eq!(v[0]["params"], serde_json::json!(["a", "b"]));
}

#[test]
fn mysql_agent_rejects_a_positional_marker_before_connecting() {
    let e = Env::new(&[
        ("ro", r#"{"driver":"mysql","host":"127.0.0.1","port":1,"read_only":true}"#),
        ("prod", r#"{"driver":"mysql","host":"127.0.0.1","port":1,"protected":true}"#),
    ]);
    std::fs::write(e.dir.path().join("config/settings.json"), r#"{"run":{"stop_on_error":false}}"#).unwrap();
    unsafe { std::env::set_var("SIESTA_MCP", "1") };
    let results = [
        e.go(&["exec", "-c", "ro", "--output", "json", "SELECT ?; SELECT 1"]),
        e.go(&["exec", "-c", "prod", "--output", "json", "--param=x=foo", "SELECT 1; SELECT :x, ?"]),
        e.go(&["export", "-c", "ro", "--sql", "SELECT ?"]),
    ];
    unsafe { std::env::remove_var("SIESTA_MCP") };
    for (code, v, text) in results {
        assert_eq!(code, 3, "{text}");
        assert_eq!(v["error"]["code"], "param_rejected");
        assert!(v["error"]["message"].as_str().unwrap().contains(":name"));
    }
}

#[test]
fn mcp_list_keeps_other_files_when_a_query_exceeds_the_limit() {
    let e = Env::new(&[]);
    let path = e.dir.path();
    std::fs::write(path.join("a.sql"), "SELECT 1").unwrap();
    let big = path.join("b.sql");
    std::fs::File::create(&big).unwrap().set_len(8 * 1024 * 1024 + 1).unwrap();
    std::fs::write(path.join("c.sql"), "SELECT 3").unwrap();
    unsafe { std::env::set_var("SIESTA_MCP", "1") };
    let (code, rows, text) = e.go(&["list", path.to_str().unwrap(), "--output", "json"]);
    let (direct, err, _) = e.go(&["list", big.to_str().unwrap(), "--output", "json"]);
    unsafe { std::env::remove_var("SIESTA_MCP") };
    assert_eq!(direct, 4);
    assert_eq!(err["error"]["code"], "agent_refused");
    assert_eq!(code, 0, "{text}");
    assert_eq!(rows[0]["statement"], "SELECT 1");
    assert_eq!(rows[1], err);
    assert_eq!(rows[2]["statement"], "SELECT 3");
}

#[test]
fn mcp_list_reports_the_parse_location_without_file_contents() {
    let e = Env::new(&[]);
    let file = e.dir.path().join("broken.sql");
    std::fs::write(&file, "SELECT 1;\nSELECT 'private text").unwrap();
    std::fs::write(e.dir.path().join("valid.sql"), "SELECT 2").unwrap();
    unsafe { std::env::set_var("SIESTA_MCP", "1") };
    let (code, v, text) = e.go(&["list", file.to_str().unwrap(), "--output", "json"]);
    let (listed, items, listing) = e.go(&["list", e.dir.path().to_str().unwrap(), "--output", "json"]);
    unsafe { std::env::remove_var("SIESTA_MCP") };
    assert_eq!(code, 3, "{text}");
    assert_eq!(v["error"]["code"], "parse_error");
    assert_eq!(v["error"]["line"], 2, "{text}");
    assert!(text.contains("broken.sql") && !text.contains("private text"));
    assert_eq!(listed, 0);
    assert_eq!(items[0], v);
    assert_eq!(items[1]["statement"], "SELECT 2");
    assert!(!listing.contains("private text"));
}

#[test]
fn list_prints_statements() {
    let e = Env::new(&[]);
    std::fs::write(e.dir.path().join("a.sql"), "-- @name one\nSELECT 1;\nDELETE FROM t;\n").unwrap();
    std::fs::write(e.dir.path().join("b.txt"), "x").unwrap();
    let (code, _, text) = e.go(&["list", e.dir.path().to_str().unwrap(), "--output", "jsonl"]);
    assert_eq!(code, 0);
    let rows: Vec<Value> = text.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(rows.len(), 2);
    assert_eq!((rows[0]["name"].as_str(), rows[0]["line"].as_u64(), rows[0]["kind"].as_str()), (Some("one"), Some(2), Some("query")));
    assert_eq!((rows[1]["statement"].as_str(), rows[1]["kind"].as_str()), (Some("DELETE FROM t"), Some("other")));
}

#[test]
fn connections_list_is_masked_and_shows_password_state() {
    let e = Env::new(&[
        ("cfg-url", r#"{"url": "mysql://u:s3cret@h/db"}"#),
        ("cfg-kc", r#"{"driver": "postgres", "host": "h", "password": "leaked"}"#),
        ("cfg-none", r#"{"driver": "postgres", "host": "h"}"#),
        ("cfg-bad", r#"{"driver": "oracle"}"#),
        ("cfg-ssh", r#"{"driver": "postgres", "host": "db", "ssh": "deploy@bastion:2222"}"#),
        ("cfg-t", r#"{"driver": "postgres", "host": "db", "statement_timeout_ms": 1500}"#),
        ("cfg-t-bad", r#"{"driver": "postgres", "host": "db", "statement_timeout_ms": -1}"#),
    ]);
    db_conn::set_password(&e.dir.path().join("config"), &e.dir.path().join("data"), "cfg-kc", "hunter2").unwrap();
    let (code, v, text) = e.go(&["connections", "--output", "json"]);
    assert_eq!(code, 0);
    assert!(!text.contains("s3cret") && !text.contains("hunter2") && !text.contains("leaked"), "{text}");
    let row = |n: &str| v.as_array().unwrap().iter().find(|c| c["name"] == n).unwrap().clone();
    assert_eq!((row("cfg-url")["password"].as_str(), row("cfg-kc")["password"].as_str(), row("cfg-none")["password"].as_str()), (Some("set"), Some("set"), Some("none")));
    assert!(row("cfg-bad")["error"].as_str().unwrap().contains("oracle"));
    assert_eq!(row("cfg-ssh")["ssh"], "deploy@bastion:2222");
    assert!(row("cfg-none").get("ssh").is_none());
    assert_eq!(row("cfg-t")["statement_timeout_ms"], 1500);
    assert!(row("cfg-none").get("statement_timeout_ms").is_none());
    assert!(row("cfg-t-bad")["error"].as_str().unwrap().contains("statement_timeout_ms"));
    let (code, _, table) = e.go(&["connections", "--output", "csv"]);
    assert!(code == 0 && table.lines().next().unwrap().contains("ssh") && table.contains("deploy@bastion:2222"), "{table}");
}

#[test]
fn a_failed_check_without_a_password_says_where_the_user_types_it() {
    let e = Env::new(&[("dead", r#"{"driver": "postgres", "host": "127.0.0.1", "port": 1, "database": "x", "user": "u"}"#)]);
    for cmd in ["test", "databases"] {
        let (code, v, _) = e.go(&["connections", cmd, "dead", "--output", "json"]);
        assert_eq!(code, 2);
        assert!(v["error"]["hint"].as_str().unwrap().contains("open Siesta"), "{v}");
    }
}

#[test]
fn mcp_connection_errors_show_only_a_fixed_reason() {
    let e = Env::new(&[
        ("dead", r#"{"driver":"mysql","host":"127.0.0.1","port":1,"user":"PRIVATE_USER"}"#),
        ("init", r#"{"driver":"sqlite","database":":memory:","init_sql":"SELECT 1; SELECT * FROM PRIVATE_TABLE"}"#),
        ("missing", r#"{"driver":"sqlite","database":"PRIVATE_PATH/missing.sqlite"}"#),
    ]);
    let cases = [
        ("test", "dead", "connection refused"),
        ("databases", "dead", "connection refused"),
        ("test", "init", "init_sql failed"),
        ("test", "missing", "other (check the connection in Siesta)"),
    ];
    unsafe { std::env::set_var("SIESTA_MCP", "1") };
    let results = cases.map(|(cmd, name, _)| e.go(&["connections", cmd, name, "--output", "json"]));
    unsafe { std::env::remove_var("SIESTA_MCP") };
    for ((code, v, text), (_, name, reason)) in results.into_iter().zip(cases) {
        assert_eq!((code, v["error"]["code"].as_str()), (2, Some("connection_failed")), "{v}");
        assert_eq!(v["error"]["message"], format!("connection '{name}': {reason}"));
        assert!(v["error"]["hint"].is_null());
        assert!(!text.contains("PRIVATE_") && !text.contains("127.0.0.1"), "{text}");
    }
    let (_, _, human) = e.go(&["connections", "test", "init", "--output", "json"]);
    assert!(human.contains("PRIVATE_TABLE"), "{human}");
}

#[test]
fn mcp_sqlite_results_do_not_include_the_database_path() {
    let e = Env::new(&[("local", r#"{"driver":"sqlite","database":"PRIVATE_DB.sqlite","read_only":true}"#)]);
    let db = e.dir.path().join("config/connections/PRIVATE_DB.sqlite");
    std::fs::File::create(&db).unwrap();
    let exec = |sql| e.go(&["exec", "-c", "local", "--output", "json", sql]);
    unsafe { std::env::set_var("SIESTA_MCP", "1") };
    let ok = exec("SELECT 1");
    let failed = exec("SELECT * FROM missing_table");
    unsafe { std::env::remove_var("SIESTA_MCP") };
    assert_eq!(ok.0, 0, "{}", ok.2);
    assert_eq!(failed.0, 5, "{}", failed.2);
    assert!(failed.2.contains("missing_table"));
    for (_, result, text) in [ok, failed] {
        assert_eq!(result.get("database"), Some(&Value::Null));
        assert!(!text.contains("PRIVATE_DB"), "{text}");
    }
    let history = db_exec::history::Store::open(&e.dir.path().join("data")).unwrap().list();
    assert_eq!(history.len(), 2);
    assert!(history.iter().all(|item| item.database.as_deref() == db.to_str()));
    assert_eq!(exec("SELECT 1").1["database"], db.to_str().unwrap());
}

enum HttpFailure { Offline, Truncated, Slow }

/// A local HTTP service that answers the connection check, then fails or stalls a query.
fn interrupted_request(failure: HttpFailure, export: bool) -> (u8, Value, String) {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::time::{Duration, Instant};
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    server.set_nonblocking(true).unwrap();
    let port = server.local_addr().unwrap().port();
    let mut cfg = serde_json::json!({"driver":"elasticsearch","host":"127.0.0.1","port":port,"ssl":{"mode":"disable"}});
    if matches!(failure, HttpFailure::Slow) {
        cfg["statement_timeout_ms"] = Value::from(150);
    }
    let e = Env::new(&[("search", &cfg.to_string())]);
    unsafe { std::env::set_var("SIESTA_MCP", "1") };
    let stub = std::thread::spawn(move || {
        let accept = || {
            let deadline = Instant::now() + Duration::from_secs(5);
            let stream = loop {
                match server.accept() {
                    Ok((s, _)) => break s,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
                    Err(e) => panic!("no HTTP request: {e}"),
                }
            };
            stream.set_nonblocking(false).unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            for line in BufReader::new(&stream).lines() {
                if line.unwrap().is_empty() { break; }
            }
            stream
        };
        let mut check = accept();
        let ok = b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 2\r\n\r\n{}";
        match failure {
            HttpFailure::Offline => {
                drop(server);
                check.write_all(ok).unwrap();
            }
            HttpFailure::Truncated | HttpFailure::Slow => {
                check.write_all(ok).unwrap();
                drop(check);
                let mut query = accept();
                query.write_all(&ok[..ok.len() - 1]).unwrap();
                if matches!(failure, HttpFailure::Slow) {
                    std::thread::sleep(Duration::from_millis(450));
                }
            }
        }
    });
    let result = if export {
        e.go(&["export", "-c", "search", "--format", "json", "--sql", "GET /"])
    } else {
        e.go(&["exec", "-c", "search", "--output", "json", "GET /"])
    };
    unsafe { std::env::remove_var("SIESTA_MCP") };
    stub.join().unwrap();
    assert!(!result.2.contains("127.0.0.1") && !result.2.contains(&port.to_string()), "{}", result.2);
    for key in ["sqlstate", "detail", "hint", "position"] {
        assert!(result.1["error"][key].is_null());
    }
    result
}

#[test]
fn mcp_reconnect_errors_hide_driver_diagnostics() {
    let (code, v, text) = interrupted_request(HttpFailure::Offline, false);
    assert_eq!((code, v["error"]["code"].as_str()), (2, Some("connection_lost")), "{text}");
    assert_eq!(v["error"]["message"], "connection refused");
}

#[test]
fn mcp_truncated_response_hides_driver_diagnostics() {
    let (code, v, text) = interrupted_request(HttpFailure::Truncated, false);
    assert_eq!((code, v["error"]["code"].as_str()), (2, Some("connection_lost")), "{text}");
    assert_eq!(v["error"]["message"], "other (check the connection in Siesta)");
}

#[test]
fn mcp_elasticsearch_statement_deadlines_are_query_errors() {
    for export in [false, true] {
        let (code, v, text) = interrupted_request(HttpFailure::Slow, export);
        assert_eq!((code, v["error"]["code"].as_str()), (5, Some("sql_error")), "{text}");
        assert!(v["error"]["message"].as_str().unwrap().contains("statement timeout"), "{text}");
    }
}

#[test]
fn export_refuses_before_connecting() {
    let e = Env::new(&[("live", r#"{"driver": "postgres", "host": "127.0.0.1", "port": 1, "database": "x", "user": "u", "protected": true}"#)]);
    let home = std::env::var_os("HOME");
    unsafe { std::env::set_var("HOME", e.dir.path()) };
    unsafe { std::env::set_var("SIESTA_MCP", "1") };
    let downloads = e.dir.path().join("Downloads");
    let code = |args: &[&str]| {
        let mut a = vec!["export", "-c", "live"];
        a.extend(args);
        e.go(&a).0
    };
    // File names that would leave ~/Downloads, hide, or become something else than data.
    for name in ["../x.csv", "/tmp/x.csv", "a/b.csv", ".x.csv", "x.sh", "x", "", "a\nb.csv"] {
        assert_eq!(code(&[&format!("--download={name}"), "--sql=SELECT 1"]), 3, "{name:?}");
    }
    assert!(!downloads.exists());
    assert_eq!(code(&["--download=x.csv", "--format=json", "--sql=SELECT 1"]), 3);
    // Writes never run again; on protected an agent can't confirm.
    assert_eq!(code(&["--sql=DELETE FROM t"]), 3);
    assert_eq!(code(&["--sql=SELECT 1; SELECT 2"]), 3);
    assert_eq!(code(&["--yes", "--sql=-- @confirm\nSELECT 1"]), 4);
    // An existing file, or a link, is refused before the query runs.
    std::fs::create_dir_all(&downloads).unwrap();
    std::fs::write(downloads.join("old.csv"), "keep").unwrap();
    std::os::unix::fs::symlink(e.dir.path().join("nowhere"), downloads.join("link.csv")).unwrap();
    for name in ["old.csv", "link.csv"] {
        assert_eq!(code(&[&format!("--download={name}"), "--sql=SELECT 1"]), 3);
    }
    assert_eq!(std::fs::read_to_string(downloads.join("old.csv")).unwrap(), "keep");
    // A failed export leaves no file behind.
    assert_eq!(code(&["--download=new.csv", "--sql=SELECT 1"]), 2);
    assert_eq!(std::fs::read_dir(&downloads).unwrap().count(), 2);
    unsafe { std::env::remove_var("SIESTA_MCP") };
    match home {
        Some(h) => unsafe { std::env::set_var("HOME", h) },
        None => unsafe { std::env::remove_var("HOME") },
    }
}

#[test]
fn undecryptable_password_exits_2_with_a_clear_message() {
    let e = Env::new(&[("cfg-enc", r#"{"driver": "postgres", "host": "127.0.0.1", "port": 1, "password_enc": "v1:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="}"#)]);
    let (code, _, text) = e.go(&["connections", "test", "cfg-enc", "--output", "json"]);
    assert_eq!(code, 2, "{text}");
    assert!(text.contains("Can't decrypt the password of `cfg-enc`") && text.contains("Set the password again"), "{text}");
}

/// What an agent (here a Claude Code shell) may not reach: other SQLite files, and files behind a
/// `.sql` link in a listed folder.
#[test]
fn agents_stay_out_of_other_files() {
    let e = Env::new(&[("lite", r#"{"driver": "sqlite", "database": "../../app.db"}"#)]);
    let at = |n: &str| e.dir.path().join(n).display().to_string();
    std::fs::write(at("app.db"), "").unwrap();
    std::fs::write(at("other.db"), "").unwrap();
    std::fs::create_dir(at("q")).unwrap();
    std::fs::write(at("secret.env"), "TOKEN=abc").unwrap();
    std::fs::write(at("q/ok.sql"), "SELECT 1;").unwrap();
    std::os::unix::fs::symlink(at("secret.env"), at("q/trap.sql")).unwrap();
    std::os::unix::fs::symlink(at("q/ok.sql"), at("q/link.sql")).unwrap();
    let (code, v, text) = e.go(&["list", &at("q"), "--output", "json"]);
    assert_eq!((code, v.as_array().unwrap().len()), (0, 2), "{text}");
    assert!(!text.contains("TOKEN"));

    let before = std::env::var_os("CLAUDECODE");
    let exec = |sql: &str| {
        let (code, v, _) = e.go(&["exec", "-c", "lite", sql, "--yes", "--output", "json"]);
        (code, v["error"]["code"].as_str().map(String::from))
    };
    unsafe { std::env::set_var("CLAUDECODE", "1") };
    let attach = format!("CREATE TABLE first(a); ATTACH '{}' AS o", at("other.db"));
    let refused = [exec(&attach), exec(&format!("VACUUM main INTO '{}'", at("copy.db")))];
    // Refused before anything ran: the batch's first statement did not happen.
    let untouched = exec("CREATE TABLE first(a)");
    unsafe { std::env::remove_var("CLAUDECODE") };
    let person = exec(&format!("ATTACH '{}' AS o", at("other.db")));
    if let Some(v) = before {
        unsafe { std::env::set_var("CLAUDECODE", v) };
    }
    assert_eq!(refused, [(4, Some("agent_refused".into())), (4, Some("agent_refused".into()))]);
    assert_eq!((untouched, person), ((0, None), (0, None)));
    assert!(!std::path::Path::new(&at("copy.db")).exists());
}

/// Refused before connecting (the server here is dead), so nothing of the batch runs.
#[test]
fn agents_run_no_programs_through_copy() {
    let e = Env::new(&[("dead", r#"{"driver": "postgres", "host": "127.0.0.1", "port": 1, "database": "x", "user": "u"}"#)]);
    let exec = |sql: &str| e.go(&["exec", "-c", "dead", sql, "--yes", "--output", "json"]).1["error"]["code"].as_str().map(String::from);
    let before = std::env::var_os("CLAUDECODE");
    unsafe { std::env::set_var("CLAUDECODE", "1") };
    let program = exec("SELECT 1; COPY (SELECT 1) TO PROGRAM 'id'");
    let stdout = exec("COPY (SELECT 1) TO STDOUT");
    unsafe { std::env::remove_var("CLAUDECODE") };
    let person = exec("COPY (SELECT 1) TO PROGRAM 'id'");
    if let Some(v) = before {
        unsafe { std::env::set_var("CLAUDECODE", v) };
    }
    assert_eq!(program.as_deref(), Some("agent_refused"));
    assert_eq!((stdout.as_deref(), person.as_deref()), (Some("connection_failed"), Some("connection_failed")));
}

#[test]
fn agents_do_not_get_around_confirmations() {
    let e = Env::new(&[("lite", r#"{"driver": "sqlite", "database": "../../app.db"}"#)]);
    std::fs::write(e.dir.path().join("app.db"), "").unwrap();
    let exec = |sql: &str| {
        let (code, v, _) = e.go(&["exec", "-c", "lite", sql, "--yes", "--output", "json"]);
        (code, v["error"]["code"].as_str().map(String::from))
    };
    let refused = (4, Some("confirmation_required".to_string()));
    assert_eq!(exec("CREATE TABLE t(a, b)").0, 0);
    std::fs::create_dir_all(e.dir.path().join("config/collections/sub")).unwrap();
    std::fs::write(e.dir.path().join("config/collections/sub/c.sql"), "-- @confirm\nDELETE FROM t WHERE a = :a;\n\nDELETE FROM t WHERE b = 1;\n").unwrap();

    let before = std::env::var_os("CLAUDECODE");
    unsafe { std::env::set_var("CLAUDECODE", "1") };
    let marked = exec("SELECT 1; delete from t /* x */ where a=99");
    let unmarked = exec("DELETE FROM t WHERE b = 2");
    std::fs::write(e.dir.path().join("config/settings.json"), r#"{"run": {"confirm_destructive": "always"}}"#).unwrap();
    let always = ["DELETE FROM t WHERE true", "INSERT INTO t VALUES (1, 2)", "DROP TABLE t"].map(exec);
    let read = exec("SELECT * FROM t");
    unsafe { std::env::remove_var("CLAUDECODE") };
    // A person's `--yes` still answers, and only for what is destructive or marked in the file run.
    let person = [exec("DELETE FROM t WHERE a = 99"), exec("DROP TABLE t")];
    if let Some(v) = before {
        unsafe { std::env::set_var("CLAUDECODE", v) };
    }
    assert_eq!(marked, refused);
    assert_eq!((unmarked.0, read.0), (0, 0));
    assert!(always.iter().all(|r| *r == refused), "{always:?}");
    assert!(person.iter().all(|r| r.0 == 0), "{person:?}");
}
