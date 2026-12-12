//! `siesta mcp`: a Model Context Protocol server on stdio (newline-delimited JSON-RPC).
//! Each tool runs this binary's CLI command with `--output json` and returns what it printed,
//! so tools behave exactly like the commands the skill documents.
//! SQL never runs with `--yes` and stdin is closed: `read_only` connections refuse writes, and
//! whatever needs confirmation (`protected`, `-- @confirm`, `run.confirm_destructive`) is refused too.

use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

/// Set for the child commands: on a `protected` connection an agent only reads (`protected_refused` otherwise).
pub(crate) const AGENT_ENV: &str = "SIESTA_MCP";

/// `tools/call` requests in progress: request id (JSON text) → child pid, once spawned.
type Calls = Arc<Mutex<HashMap<String, Option<u32>>>>;

/// Each `tools/call` runs on its own thread, so `notifications/cancelled` is read while it runs:
/// the child gets SIGTERM, which cancels its statement on the server, and the request gets no reply.
/// When the client goes away (stdin closes), every child gets SIGTERM.
pub(crate) fn serve() -> u8 {
    let stdin = std::io::stdin();
    let out = Arc::new(Mutex::new(std::io::stdout()));
    let calls: Calls = Arc::default();
    let send = |out: &Mutex<std::io::Stdout>, r: Value| {
        let mut o = out.lock().unwrap();
        writeln!(o, "{r}").is_ok() && o.flush().is_ok()
    };
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let msg = match serde_json::from_str::<Value>(&line) {
            Ok(msg) => msg,
            Err(e) => {
                if !send(&out, json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": e.to_string()}})) {
                    break;
                }
                continue;
            }
        };
        match (msg["method"].as_str(), msg.get("id")) {
            (Some("notifications/cancelled"), _) => {
                // A call not yet spawned is dropped by its thread; a finished one is not in the map.
                if let Some(Some(pid)) = calls.lock().unwrap().remove(&msg["params"]["requestId"].to_string()) {
                    terminate(pid);
                }
            }
            (Some("tools/call"), Some(id)) => {
                let key = id.to_string();
                calls.lock().unwrap().insert(key.clone(), None);
                let (out, calls) = (out.clone(), calls.clone());
                std::thread::spawn(move || {
                    let on_spawn = |pid| match calls.lock().unwrap().get_mut(&key) {
                        Some(slot) => *slot = Some(pid),
                        None => terminate(pid),
                    };
                    let reply = handle(&msg, &on_spawn);
                    // Gone from the map = cancelled: no reply.
                    if calls.lock().unwrap().remove(&key).is_some()
                        && let Some(r) = reply
                    {
                        send(&out, r);
                    }
                });
            }
            _ => {
                if let Some(r) = handle(&msg, &|_| {})
                    && !send(&out, r)
                {
                    break;
                }
            }
        }
    }
    for pid in calls.lock().unwrap().values().flatten() {
        terminate(*pid);
    }
    0
}

/// SIGTERM: the CLI cancels its running statement on the server and exits.
// ponytail: `kill` command instead of a libc dependency. A pid freed between the child's exit and
// its removal from `Calls` could be reused; that window is microseconds.
fn terminate(pid: u32) {
    let _ = Command::new("kill").args(["-TERM", &pid.to_string()]).status();
}

/// The reply to one message; `None` for notifications. `on_spawn` gets a tool's child pid.
fn handle(msg: &Value, on_spawn: &dyn Fn(u32)) -> Option<Value> {
    let id = msg.get("id")?.clone();
    let params = msg.get("params").cloned().unwrap_or(Value::Null);
    let result = match msg["method"].as_str().unwrap_or("") {
        "initialize" => Ok(json!({
            "protocolVersion": params["protocolVersion"].as_str().unwrap_or("2025-06-18"),
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "siesta", "version": env!("CARGO_PKG_VERSION")},
            "instructions": "Query Postgres / MySQL / SQLite databases, Elasticsearch clusters and MongoDB through Siesta connections. Start with \
                `connections` (its `driver` tells SQL from `elasticsearch` and `mongodb`; `test_connection` and `databases` \
                check one; the user creates and edits connections), then `schema` for the names of tables, and `schema` with `table` for its columns (Elasticsearch: \
                indices and mapping fields; MongoDB: collections with fields sampled from documents) before writing a query. On an \
                Elasticsearch connection `run_sql` takes Kibana console requests instead of SQL: a `METHOD /path` line, then a JSON body. \
                On a MongoDB connection it takes mongosh calls: `db.<collection>.find({…}).sort({…})`, `aggregate([…])`, `updateOne(…)`, \
                `db.runCommand({…})`, `show collections` (one call per statement; no variables or functions). `run_sql` can write, except on `read_only` \
                and `protected` connections, where it only reads. Anything refused (exit 4) is for the user to run.",
        })),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({"tools": tools()})),
        "tools/call" => call(params["name"].as_str().unwrap_or(""), &params["arguments"], on_spawn),
        m => Err((-32601, format!("unknown method '{m}'"))),
    };
    Some(match result {
        Ok(r) => json!({"jsonrpc": "2.0", "id": id, "result": r}),
        Err((code, message)) => json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}),
    })
}

fn call(name: &str, args: &Value, on_spawn: &dyn Fn(u32)) -> Result<Value, (i64, String)> {
    let (argv, input) = argv(name, args).map_err(|e| (-32602, e))?;
    let mut child = Command::new(std::env::current_exe().map_err(|e| (-32603, e.to_string()))?)
        .args(&argv)
        .env(AGENT_ENV, "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| (-32603, e.to_string()))?;
    on_spawn(child.id());
    // Always close stdin: no command may wait for input (and no prompt can be answered).
    if let Some(mut s) = child.stdin.take() {
        let _ = s.write_all(input.unwrap_or_default().as_bytes());
    }
    let o = child.wait_with_output().map_err(|e| (-32603, e.to_string()))?;
    let code = o.status.code().unwrap_or(-1);
    let mut text = String::from_utf8_lossy(&o.stdout).trim_end().to_string();
    let err = String::from_utf8_lossy(&o.stderr);
    if !err.trim().is_empty() {
        text += &format!("\n\nstderr:\n{}", err.trim_end());
    }
    if code != 0 {
        text += &format!("\n\nexit code {code} (2 connection error · 3 bad input · 4 refused: read-only connection or needs confirmation, ask the user · 5 SQL / Elasticsearch / MongoDB error)");
    }
    Ok(json!({"content": [{"type": "text", "text": text}], "isError": code != 0}))
}

/// The agent may name only query files (`.sql` / `.es` / `.mongodb.js`), also behind a symlink:
/// the tools print statement text, so any other path would read an arbitrary file (`~/.ssh/…`, `.env`).
fn query_file(p: &str) -> Result<(), String> {
    if siesta_workspace::is_query_file(Path::new(p)) {
        Ok(())
    } else {
        Err(format!("'{p}' is not a .sql, .es or .mongodb.js file"))
    }
}

/// CLI arguments for a tool call, plus stdin for the child.
fn argv(tool: &str, a: &Value) -> Result<(Vec<String>, Option<String>), String> {
    let str_of = |k: &str| a.get(k).and_then(Value::as_str).map(String::from);
    let mut v: Vec<String> = vec![];
    let opt = |v: &mut Vec<String>, k: &str, flag: &str| {
        // One `--flag=value` argument: a value starting with `-` stays a value, never a flag.
        if let Some(x) = a.get(k).filter(|x| !x.is_null()) {
            v.push(format!("{flag}={}", x.as_str().map_or_else(|| x.to_string(), String::from)));
        }
    };
    let conn = |v: &mut Vec<String>| {
        opt(v, "connection", "--connection");
        opt(v, "database", "--database");
    };
    let json = ["--output".to_string(), "json".into()];
    let mut input = None;
    match tool {
        "connections" => {
            v.push("connections".into());
            v.extend(json);
        }
        // Names go after `--`: one starting with `-` stays a name, never a flag.
        "test_connection" | "databases" => {
            let name = str_of("connection").ok_or("give 'connection'")?;
            let sub = if tool == "test_connection" { "test" } else { "databases" };
            v.extend(["connections".into(), sub.into()]);
            v.extend(json);
            v.extend(["--".into(), name]);
        }
        "list_statements" => {
            v.push("list".into());
            if let Some(p) = str_of("path") {
                if !Path::new(&p).is_dir() {
                    query_file(&p)?;
                }
                v.push(p);
            }
            v.extend(json);
        }
        "schema" => {
            v.push("schema".into());
            let table = str_of("table");
            conn(&mut v);
            if a.get("ddl").and_then(Value::as_bool) == Some(true) {
                v.push("--ddl".into());
            }
            // Without a table an agent gets names only: every column of every table is a lot of context.
            if table.is_none() {
                if a.get("detail").and_then(Value::as_bool) != Some(true) {
                    v.push("--names".into());
                }
                opt(&mut v, "filter", "--filter");
            }
            v.extend(json);
            // After `--`, so a name starting with `-` stays a name.
            if let Some(t) = table {
                v.extend(["--".into(), t]);
            }
        }
        "run_sql" => {
            match (str_of("sql"), str_of("file")) {
                // SQL via stdin: text starting with `--` would otherwise parse as a flag.
                (Some(sql), None) => {
                    input = Some(sql);
                    v.extend(["exec".into(), "-".into()]);
                }
                (None, Some(file)) => {
                    query_file(&file)?;
                    v.extend(["run".into(), file]);
                    // Only `@name`, `:LINE`, `#N`: anything else (`--yes`) would reach the CLI as a flag.
                    for s in a.get("statements").and_then(Value::as_array).into_iter().flatten() {
                        match s.as_str() {
                            Some(s) if s.starts_with(['@', ':', '#']) => v.push(s.into()),
                            _ => return Err(format!("statement {s} is not @name, :LINE or #N")),
                        }
                    }
                }
                _ => return Err("give exactly one of 'sql' or 'file'".into()),
            }
            params(a, &mut v)?;
            conn(&mut v);
            opt(&mut v, "max_rows", "--max-rows");
            v.extend(json);
        }
        "export" => {
            // The CLI enforces the limits of `--download`: a plain name, ~/Downloads, no overwrite.
            v.push(format!("--download={}", str_of("file_name").ok_or("give 'file_name'")?));
            conn(&mut v);
            params(a, &mut v)?;
            match (str_of("sql"), str_of("file"), str_of("statement")) {
                (Some(sql), None, None) => {
                    input = Some(sql);
                    v.push("--sql=-".into());
                }
                (None, Some(file), statement) => {
                    query_file(&file)?;
                    v.extend(["--".into(), file]);
                    match statement {
                        Some(s) if s.starts_with(['@', ':', '#']) => v.push(s),
                        Some(s) => return Err(format!("statement {s} is not @name, :LINE or #N")),
                        None => {}
                    }
                }
                _ => return Err("give exactly one of 'sql' or 'file' (with an optional 'statement')".into()),
            }
            v.insert(0, "export".into());
        }
        _ => return Err(format!("unknown tool '{tool}'")),
    }
    Ok((v, input))
}

/// The `params` object as `--param` arguments.
fn params(a: &Value, v: &mut Vec<String>) -> Result<(), String> {
    match a.get("params") {
        None | Some(Value::Null) => Ok(()),
        Some(Value::Object(o)) => {
            for (name, value) in o {
                let value = match value {
                    Value::String(s) => s.clone(),
                    Value::Number(_) | Value::Bool(_) => value.to_string(),
                    _ => return Err(format!("parameter '{name}' must be a string, number or boolean")),
                };
                if !crate::run::is_param_name(name) {
                    return Err(format!("'{name}' is not a parameter name (letters, digits and _)"));
                }
                // One argument: nothing in a value can become a flag.
                v.push(format!("--param={name}={value}"));
            }
            Ok(())
        }
        Some(_) => Err("'params' must be an object: {name: value}".into()),
    }
}

fn tools() -> Value {
    let s = |d: &str| json!({"type": "string", "description": d});
    let connection = s("Connection name (see `connections`); for a file, overrides its `-- @connection`");
    let database = s("Database on that server (overrides `-- @database` and the connection's default)");
    let tool = |name: &str, d: &str, props: Value, required: &[&str], read_only: bool| {
        json!({"name": name, "description": d, "inputSchema": {"type": "object", "properties": props, "required": required},
               "annotations": {"readOnlyHint": read_only}})
    };
    json!([
        tool("connections", "Every connection: name, driver, host, ssh (SSH tunnel), database, user, read_only, protected, statement_timeout_ms (its own timeout, 0 = none; absent: the settings' one); secrets masked.", json!({}), &[], true),
        tool("test_connection", "Open a connection and report the server version.", json!({"connection": s("Connection name")}), &["connection"], true),
        tool("databases", "Databases on the server of a connection that its credentials can access.", json!({"connection": s("Connection name")}), &["connection"], true),
        tool("list_statements", "Statements of a .sql / .es / .mongodb.js file or every such file under a directory: file, line, name, first line, kind.",
            json!({"path": s("File or directory (default: current directory)")}), &[], true),
        tool("schema", "Structure of a connection. Without `table`: only the names of tables and views (Elasticsearch: indices; MongoDB: collections); narrow them with `filter`. \
            With `table`: its columns, indexes and foreign keys (Elasticsearch: mapping fields; MongoDB: fields seen in sample documents). `detail` gives columns of every listed table at once (use with `filter`). \
            The CREATE statement of a table with `ddl` (Elasticsearch: `PUT /index` with the mapping; MongoDB: `db.createCollection` and `createIndex` calls).",
            json!({"table": s("`table` or `schema.table`; none = the list of tables and views"), "connection": connection, "database": database,
                   "filter": s("Without `table`: only names containing this text, case ignored (with a `.`: `schema.table`)"),
                   "detail": json!({"type": "boolean", "description": "Without `table`: columns and indexes of every listed table"}),
                   "ddl": json!({"type": "boolean", "description": "Return the table's CREATE statement"})}), &[], true),
        tool("run_sql", "Run SQL (or Elasticsearch requests, or MongoDB calls) and return siesta.run/v1 JSON per statement (columns, rows, rows_truncated, rows_affected, duration_ms). \
            Give `sql` (with `connection`) or a `file` (with optional `statements`). On an Elasticsearch connection `sql` holds \
            requests in Kibana console format (`GET /index/_search` then a JSON body); search hits come back as rows (`_id` + `_source` fields), \
            other responses as one `response` JSON cell. On a MongoDB connection `sql` holds mongosh calls, one per line or `;` \
            (`db.orders.find({status: 'new'}).sort({at: -1})`, `db.orders.aggregate([…])`); documents come back as rows. Refused with exit 4 before anything runs: \
            writes on a `read_only` connection (`read_only_refused`) or a `protected` one (`protected_refused`); SQLite `ATTACH` and `VACUUM INTO`, Postgres `COPY` with `PROGRAM` or a server file (`agent_refused`); statements that need confirmation (`-- @confirm`, \
            also the same statement given as `sql`; every write when `run.confirm_destructive` is `always`) — ask the user to run those.",
            json!({"sql": s("SQL text, Elasticsearch requests or MongoDB calls (by the connection's driver); one or several statements"), "file": s("A .sql / .es / .mongodb.js file to run instead of `sql`"),
                   "statements": json!({"type": "array", "items": {"type": "string"}, "description": "Statements of `file`: `@name`, `:LINE` or `#N`; none = all"}),
                   "params": json!({"type": "object", "additionalProperties": {"type": ["string", "number", "boolean"]},
                       "description": "SQL only: values of the statements' `:name` / `:'name'` parameters (`list_statements` shows them); put in as literals, never quote them yourself"}),
                   "connection": connection, "database": database,
                   "max_rows": json!({"type": "integer", "description": "Rows per statement (default 100; 0 = the results.max_rows cap)"})}),
            &[], false),
        tool("export", "Save every row of one read (SELECT, an Elasticsearch `_search` or `_sql`, or a MongoDB find / aggregate) as a new file in the user's ~/Downloads; the rows are not returned, only the path and their count. \
            Existing files are never overwritten; at most 1 GiB. Give `sql` (with `connection`) or a `file` with an optional `statement`. Only reads are accepted; functions called inside a read still run.",
            json!({"file_name": s("Name only, ending in .csv, .json or .jsonl (MongoDB: .json / .jsonl); no folders"),
                   "sql": s("One statement"), "file": s("A .sql / .es / .mongodb.js file instead of `sql`"), "statement": s("`@name`, `:LINE` or `#N` of `file`; needed when it holds several"),
                   "params": json!({"type": "object", "additionalProperties": {"type": ["string", "number", "boolean"]}, "description": "SQL only: values of `:name` parameters"}),
                   "connection": connection, "database": database}), &["file_name"], false),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocol_and_arguments() {
        let handle = |m: &Value| handle(m, &|_| {});
        let init = handle(&json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-03-26"}})).unwrap();
        assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
        assert!(handle(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"})).is_none());
        assert_eq!(handle(&json!({"jsonrpc": "2.0", "id": 2, "method": "nope"})).unwrap()["error"]["code"], -32601);

        for t in tools().as_array().unwrap() {
            let n = t["name"].as_str().unwrap();
            let args = match n {
                "test_connection" | "databases" => json!({"connection": "dev"}),
                "export" => json!({"file_name": "a.csv", "sql": "SELECT 1"}),
                _ => json!({"sql": "SELECT 1"}),
            };
            assert!(argv(n, &args).is_ok(), "{n}");
        }
        assert_eq!(argv("test_connection", &json!({"connection": "dev"})).unwrap().0.join(" "), "connections test --output json -- dev");
        let (v, input) = argv("run_sql", &json!({"sql": "-- x\nSELECT 1", "connection": "dev", "max_rows": 5})).unwrap();
        assert_eq!(v.join(" "), "exec - --connection=dev --max-rows=5 --output json");
        assert_eq!(input.as_deref(), Some("-- x\nSELECT 1"));
        let (v, _) = argv("run_sql", &json!({"file": "a.sql", "statements": ["@users", ":3"]})).unwrap();
        assert_eq!(v.join(" "), "run a.sql @users :3 --output json");
        assert!(!v.contains(&"--yes".to_string()));
        let (v, input) = argv("export", &json!({"file_name": "--yes", "sql": "SELECT 1", "connection": "dev"})).unwrap();
        assert_eq!((v.join(" ").as_str(), input.as_deref()), ("export --download=--yes --connection=dev --sql=-", Some("SELECT 1")));
        assert_eq!(argv("export", &json!({"file_name": "a.csv", "file": "a.sql", "statement": "@u", "params": {"a": 1}})).unwrap().0.join(" "), "export --download=a.csv --param=a=1 -- a.sql @u");
        assert!(argv("export", &json!({"file_name": "a.csv", "file": "a.sql", "statement": "--yes"})).is_err());
        assert!(argv("export", &json!({"file_name": "a.csv"})).is_err());
        assert!(argv("export", &json!({"sql": "x"})).is_err());
        let (v, _) = argv("run_sql", &json!({"sql": "SELECT :a, :b", "params": {"a": "--yes", "b": 5}})).unwrap();
        assert_eq!(v.join(" "), "exec - --param=a=--yes --param=b=5 --output json");
        for bad in [json!({"a=b": 1}), json!({"--yes": 1}), json!({"a": [1]}), json!([1])] {
            assert!(argv("run_sql", &json!({"sql": "x", "params": bad})).is_err(), "{bad}");
        }
        // No flag gets in through a value: `--yes` would skip confirmations.
        assert!(argv("run_sql", &json!({"file": "a.sql", "statements": ["--yes"]})).is_err());
        assert_eq!(argv("run_sql", &json!({"sql": "x", "connection": "--yes"})).unwrap().0[2], "--connection=--yes");
        assert!(argv("run_sql", &json!({})).is_err());
        assert!(argv("run_sql", &json!({"sql": "x", "file": "a.sql"})).is_err());
        let schema = |a: Value| argv("schema", &a).unwrap().0.join(" ");
        assert_eq!(schema(json!({"table": "t", "ddl": true, "filter": "x"})), "schema --ddl --output json -- t");
        assert_eq!(schema(json!({})), "schema --names --output json");
        assert_eq!(schema(json!({"detail": true, "filter": "--ddl"})), "schema --filter=--ddl --output json");
    }

    #[test]
    fn only_query_files_can_be_named() {
        let dir = tempfile::tempdir().unwrap();
        let p = |n: &str| dir.path().join(n).to_string_lossy().into_owned();
        std::fs::write(p("secret.env"), "TOKEN=x").unwrap();
        std::fs::write(p("q.es"), "GET /").unwrap();
        std::os::unix::fs::symlink(p("secret.env"), p("trap.sql")).unwrap();
        std::fs::write(p("q.mongodb.js"), "show dbs").unwrap();
        std::os::unix::fs::symlink(p("secret.env"), p("trap.mongodb.js")).unwrap();
        assert!(argv("run_sql", &json!({"file": p("q.es")})).is_ok());
        assert!(argv("run_sql", &json!({"file": p("q.mongodb.js")})).is_ok());
        assert!(argv("list_statements", &json!({"path": p("q.es")})).is_ok());
        assert!(argv("list_statements", &json!({"path": dir.path()})).is_ok());
        for bad in [p("secret.env"), p("trap.sql"), p("trap.mongodb.js"), "/etc/hosts".into()] {
            assert!(argv("run_sql", &json!({"file": bad})).unwrap_err().contains("not a .sql, .es or .mongodb.js file"), "{bad}");
            assert!(argv("list_statements", &json!({"path": bad})).is_err(), "{bad}");
        }
    }
}
