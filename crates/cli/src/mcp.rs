//! `siesta mcp`: a Model Context Protocol server on stdio (newline-delimited JSON-RPC).
//! Each tool runs this binary's CLI command with `--output json` and returns what it printed,
//! so tools behave exactly like the commands the skill documents.
//! SQL never runs with `--yes` and stdin is closed: `read_only` connections refuse writes, and
//! whatever needs confirmation (`protected`, `-- @confirm`, `run.confirm_destructive`) is refused too.

use std::collections::HashMap;
use std::io::{BufRead, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

/// Set for the child commands: on a `protected` connection an agent only reads (`protected_refused` otherwise).
pub(crate) const AGENT_ENV: &str = "SIESTA_MCP";

const MAX_REQUEST: usize = 1024 * 1024;
const MAX_OUTPUT: usize = 8 * 1024 * 1024;
const MAX_CALLS: usize = 8;

#[derive(Default)]
struct Call {
    pid: Option<rustix::process::Pid>,
    cancelled: bool,
}

impl Call {
    fn cancel(&mut self) {
        self.cancelled = true;
        if let Some(pid) = self.pid.take() {
            let _ = rustix::process::kill_process(pid, rustix::process::Signal::TERM);
        }
    }
}

fn error(id: &Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

/// Limit before parsing. Drain an oversized frame without buffering the rest of it.
fn frame(input: &mut impl BufRead) -> std::io::Result<Option<Result<Value, Value>>> {
    let mut line = Vec::new();
    loop {
        line.clear();
        if input.by_ref().take(MAX_REQUEST as u64 + 1).read_until(b'\n', &mut line)? == 0 {
            return Ok(None);
        }
        if line.len() > MAX_REQUEST {
            if !line.ends_with(b"\n") {
                input.skip_until(b'\n')?;
            }
            return Ok(Some(Err(error(&Value::Null, -32600, "request exceeds 1 MiB"))));
        }
        if !line.iter().all(u8::is_ascii_whitespace) {
            break;
        }
    }
    let msg = match serde_json::from_slice::<Value>(&line) {
        Ok(m) => m,
        Err(_) => return Ok(Some(Err(error(&Value::Null, -32700, "invalid JSON")))),
    };
    if msg["jsonrpc"] != "2.0" || !msg["method"].is_string()
        || msg.get("id").is_some_and(|id| !(id.is_string() || id.is_i64() || id.is_u64()))
    {
        return Ok(Some(Err(error(&Value::Null, -32600, "invalid request"))));
    }
    Ok(Some(Ok(msg)))
}

fn send(reply: Value) -> bool {
    let mut out = std::io::stdout().lock();
    writeln!(out, "{reply}").is_ok() && out.flush().is_ok()
}

/// Keep a cancelled call's slot until the worker exits. Neither a duplicate id
/// nor a cancellation can replace a running child or evade the concurrency cap.
pub(crate) fn serve() -> u8 {
    let mut input = std::io::stdin().lock();
    let mut calls: HashMap<String, (Arc<Mutex<Call>>, std::thread::JoinHandle<()>)> = HashMap::new();
    while let Ok(Some(frame)) = frame(&mut input) {
        let msg = match frame {
            Ok(msg) => msg,
            Err(e) => {
                if !send(e) { break; }
                continue;
            }
        };
        calls.retain(|_, (_, worker)| !worker.is_finished());
        match (msg["method"].as_str(), msg.get("id")) {
            (Some("notifications/cancelled"), None) => {
                if let Some((call, _)) = calls.get(&msg["params"]["requestId"].to_string()) {
                    call.lock().unwrap().cancel();
                }
            }
            (Some("tools/call"), Some(id)) => {
                let key = id.to_string();
                if calls.contains_key(&key) {
                    if !send(error(&Value::Null, -32600, "duplicate active request id")) { break; }
                    continue;
                }
                if calls.len() >= MAX_CALLS {
                    if !send(error(id, -32000, "too many concurrent tool calls")) { break; }
                    continue;
                }
                let call = Arc::new(Mutex::new(Call::default()));
                let slot = call.clone();
                let id = id.clone();
                match std::thread::Builder::new().spawn(move || {
                    let reply = handle(&msg, &slot);
                    if !slot.lock().unwrap().cancelled && let Some(r) = reply {
                        send(r);
                    }
                }) {
                    Ok(worker) => { calls.insert(key, (call, worker)); }
                    Err(_) => { if !send(error(&id, -32603, "cannot start worker")) { break; } }
                }
            }
            _ => {
                if let Some(r) = handle(&msg, &Mutex::default()) && !send(r) {
                    break;
                }
            }
        }
    }
    for (call, _) in calls.values() {
        call.lock().unwrap().cancel();
    }
    0
}

/// The reply to one message, or None for notifications.
fn handle(msg: &Value, slot: &Mutex<Call>) -> Option<Value> {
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
        "tools/call" => call(params["name"].as_str().unwrap_or(""), params.get("arguments").unwrap_or(&json!({})), slot),
        m => Err((-32601, format!("unknown method '{m}'"))),
    };
    Some(match result {
        Ok(r) => json!({"jsonrpc": "2.0", "id": id, "result": r}),
        Err((code, message)) => json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}),
    })
}

fn call(name: &str, args: &Value, slot: &Mutex<Call>) -> Result<Value, (i64, String)> {
    let (argv, input) = argv(name, args).map_err(|e| (-32602, e))?;
    let mut command = Command::new(std::env::current_exe().map_err(|e| (-32603, e.to_string()))?);
    command.args(&argv).env(AGENT_ENV, "1").stdin(Stdio::piped()).stdout(Stdio::piped())
        // Human warnings and driver diagnostics can include private configuration.
        .stderr(Stdio::null());
    let mut child = {
        let mut state = slot.lock().unwrap();
        if state.cancelled {
            return Err((-32603, "cancelled".into()));
        }
        let child = command.spawn().map_err(|e| (-32603, e.to_string()))?;
        state.pid = Some(rustix::process::Pid::from_child(&child));
        child
    };
    // Close stdin even on an empty request. No command can answer a prompt.
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(input.unwrap_or_default().as_bytes());
    }
    let mut bytes = Vec::new();
    let read = child.stdout.take().unwrap().take(MAX_OUTPUT as u64 + 1).read_to_end(&mut bytes);
    // Stop accepting signals for this pid before wait can release it for reuse.
    slot.lock().unwrap().pid = None;
    if read.is_err() || bytes.len() > MAX_OUTPUT {
        let _ = child.kill();
        let _ = child.wait();
        return Err((-32603, "cannot return tool output (8 MiB limit); the command may have run".into()));
    }
    let code = child.wait().map_err(|e| (-32603, e.to_string()))?.code().unwrap_or(-1);
    let mut text = String::from_utf8_lossy(&bytes).trim_end().to_string();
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

/// Check the advertised argument types before translating to CLI flags. In particular,
/// an invalid selector must never turn into a request to run the whole file.
fn validate(tool: &str, args: &Value) -> Result<(), String> {
    static TOOLS: std::sync::LazyLock<Value> = std::sync::LazyLock::new(tools);
    let spec = TOOLS.as_array().unwrap().iter().find(|t| t["name"] == tool).ok_or("unknown tool")?;
    let schema = &spec["inputSchema"];
    let args = args.as_object().ok_or("arguments must be an object")?;
    for key in schema["required"].as_array().unwrap() {
        if !args.contains_key(key.as_str().unwrap()) {
            return Err(format!("missing argument {key}"));
        }
    }
    for (key, value) in args {
        let valid = match schema["properties"][key]["type"].as_str() {
            Some("string") => value.as_str().is_some_and(|s| !s.contains('\0') && (!s.trim().is_empty() || (key == "filter" && s.is_empty()))),
            Some("boolean") => value.is_boolean(),
            Some("integer") => value.is_u64(),
            Some("object") => value.is_object(), // params() checks keys and values.
            Some("array") => value.as_array().is_some_and(|a| !a.is_empty() && a.iter().all(Value::is_string)),
            _ => return Err("unknown argument".into()),
        };
        if !valid {
            return Err(format!("invalid argument '{key}'"));
        }
    }
    if args.contains_key("statements") && !args.contains_key("file") {
        return Err("'statements' requires 'file'".into());
    }
    Ok(())
}

/// CLI arguments for a tool call, plus stdin for the child.
fn argv(tool: &str, a: &Value) -> Result<(Vec<String>, Option<String>), String> {
    validate(tool, a)?;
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
            v.extend(json);
            if let Some(p) = str_of("path") {
                if !Path::new(&p).is_dir() {
                    query_file(&p)?;
                }
                v.extend(["--".into(), p]);
            }
        }
        "schema" => {
            v.push("schema".into());
            let table = str_of("table");
            conn(&mut v);
            if a.get("ddl").and_then(Value::as_bool) == Some(true) {
                if table.is_none() {
                    return Err("'ddl' requires 'table'".into());
                }
                v.push("--ddl".into());
            }
            // Without a table an agent gets names only: every column of every table is a lot of context.
            if table.is_none() {
                if a.get("detail").and_then(Value::as_bool) != Some(true) {
                    v.push("--names".into());
                }
                if a.get("filter").and_then(Value::as_str) != Some("") {
                    opt(&mut v, "filter", "--filter");
                }
            }
            v.extend(json);
            // After `--`, so a name starting with `-` stays a name.
            if let Some(t) = table {
                v.extend(["--".into(), t]);
            }
        }
        "run_sql" => {
            let mut positional = Vec::new();
            match (str_of("sql"), str_of("file")) {
                // SQL via stdin: text starting with `--` would otherwise parse as a flag.
                (Some(sql), None) => {
                    input = Some(sql);
                    v.extend(["exec".into(), "-".into()]);
                }
                (None, Some(file)) => {
                    query_file(&file)?;
                    v.push("run".into());
                    positional.extend(["--".into(), file]);
                    for s in a.get("statements").and_then(Value::as_array).into_iter().flatten() {
                        match s.as_str() {
                            Some(s) if s.starts_with(['@', ':', '#']) && !s.contains('\0') => positional.push(s.into()),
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
            v.extend(positional);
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
                    Value::String(s) if !s.contains('\0') => s.clone(),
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
        json!({"name": name, "description": d, "inputSchema": {"type": "object", "properties": props, "required": required, "additionalProperties": false},
               "annotations": {"readOnlyHint": read_only}})
    };
    json!([
        tool("connections", "Configured connections: name, driver, read_only, protected, statement_timeout_ms (null uses settings, 0 disables the timeout).", json!({}), &[], true),
        tool("test_connection", "Open a connection and report the server version.", json!({"connection": s("Connection name")}), &["connection"], true),
        tool("databases", "Databases on the server of a connection that its credentials can access.", json!({"connection": s("Connection name")}), &["connection"], true),
        tool("list_statements", "List statements with file, line, name, first line and kind for a .sql / .es / .mongodb.js file or directory. A directory listing includes an error entry for each refused or malformed file.",
            json!({"path": s("File or directory (default: current directory)")}), &[], true),
        tool("schema", "Structure of a connection. Without `table`: only the names of tables and views (Elasticsearch: indices; MongoDB: collections); narrow them with `filter`. \
            With `table`: its columns, indexes and foreign keys (Elasticsearch: mapping fields; MongoDB: fields seen in sample documents). `detail` gives columns of every listed table at once (use with `filter`). \
            The CREATE statement of a table with `ddl` (Elasticsearch: `PUT /index` with the mapping; MongoDB: `db.createCollection` and `createIndex` calls).",
            json!({"table": s("`table` or `schema.table`; none = the list of tables and views"), "connection": connection, "database": database,
                   "filter": s("Without `table`: only names containing this text, case ignored (with a `.`: `schema.table`)"),
                   "detail": json!({"type": "boolean", "description": "Without `table`: columns and indexes of every listed table"}),
                   "ddl": json!({"type": "boolean", "description": "Return the table's CREATE statement. Requires table."})}), &["connection"], true),
        tool("run_sql", "Run SQL (or Elasticsearch requests, or MongoDB calls) and return siesta.run/v1 JSON per statement (columns, rows, rows_truncated, rows_affected, duration_ms). \
            Give `sql` (with `connection`) or a `file` (with optional `statements`). On an Elasticsearch connection `sql` holds \
            requests in Kibana console format (`GET /index/_search` then a JSON body); search hits come back as rows (`_id` + `_source` fields), \
            other responses as one `response` JSON cell. On a MongoDB connection `sql` holds mongosh calls, one per line or `;` \
            (`db.orders.find({status: 'new'}).sort({at: -1})`, `db.orders.aggregate([…])`); documents come back as rows. Refused with exit 4 before anything runs: \
            writes on a `read_only` connection (`read_only_refused`) or a `protected` one (`protected_refused`); MySQL file operations and executable comments, SQLite `ATTACH` and `VACUUM INTO`, Postgres `COPY` with `PROGRAM` or a server file (`agent_refused`); statements that need confirmation (`-- @confirm`, \
            also the same statement given as `sql`; every write when `run.confirm_destructive` is `always`) — ask the user to run those.",
            json!({"sql": s("SQL text, Elasticsearch requests or MongoDB calls (by the connection's driver); one or several statements"), "file": s("A .sql / .es / .mongodb.js file to run instead of `sql`"),
                   "statements": json!({"type": "array", "minItems": 1, "items": {"type": "string"}, "description": "Statements of `file`: `@name`, `:LINE` or `#N`; omit for all"}),
                   "params": json!({"type": "object", "additionalProperties": {"type": ["string", "number", "boolean"]},
                       "description": "SQL only: values of the statements' `:name` / `:'name'` parameters (`list_statements` shows them); put in as literals, never quote them yourself"}),
                   "connection": connection, "database": database,
                   "max_rows": json!({"type": "integer", "minimum": 0, "description": "Rows per statement (default 100; 0 = the results.max_rows cap)"})}),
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
        let handle = |m: &Value| handle(m, &Mutex::default());
        let init = handle(&json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-03-26"}})).unwrap();
        assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
        assert!(handle(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"})).is_none());
        assert_eq!(handle(&json!({"jsonrpc": "2.0", "id": 2, "method": "nope"})).unwrap()["error"]["code"], -32601);

        for t in tools().as_array().unwrap() {
            let n = t["name"].as_str().unwrap();
            let args = match n {
                "test_connection" | "databases" | "schema" => json!({"connection": "dev"}),
                "export" => json!({"file_name": "a.csv", "sql": "SELECT 1"}),
                "run_sql" => json!({"sql": "SELECT 1"}),
                _ => json!({}),
            };
            assert!(argv(n, &args).is_ok(), "{n}");
        }
        assert_eq!(argv("test_connection", &json!({"connection": "dev"})).unwrap().0.join(" "), "connections test --output json -- dev");
        let (v, input) = argv("run_sql", &json!({"sql": "-- x\nSELECT 1", "connection": "dev", "max_rows": 5})).unwrap();
        assert_eq!(v.join(" "), "exec - --connection=dev --max-rows=5 --output json");
        assert_eq!(input.as_deref(), Some("-- x\nSELECT 1"));
        let (v, _) = argv("run_sql", &json!({"file": "a.sql", "statements": ["@users", ":3"]})).unwrap();
        assert_eq!(v.join(" "), "run --output json -- a.sql @users :3");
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
        let schema = |mut a: Value| { a["connection"] = json!("dev"); argv("schema", &a).unwrap().0.join(" ") };
        assert_eq!(schema(json!({"table": "t", "ddl": true, "filter": "x"})), "schema --connection=dev --ddl --output json -- t");
        assert_eq!(schema(json!({})), "schema --connection=dev --names --output json");
        assert_eq!(schema(json!({"filter": ""})), schema(json!({})));
        assert_eq!(argv("schema", &json!({"connection":"dev", "ddl":true})).unwrap_err(), "'ddl' requires 'table'");
        assert!(argv("schema", &json!({"connection":"dev", "filter":"\0"})).is_err());
        assert_eq!(schema(json!({"detail": true, "filter": "--ddl"})), "schema --connection=dev --filter=--ddl --output json");
    }

    #[test]
    fn invalid_arguments_never_expand_a_selection() {
        for args in [
            json!({"file":"a.sql", "statements":"@one"}),
            json!({"file":"a.sql", "statements":[]}),
            json!({"file":"a.sql", "statement":"@one"}),
            json!({"sql":"SELECT 1", "max_rows":-1}),
            json!({"sql":"SELECT 1", "statements":["#1"]}),
            json!({"sql":"SELECT 1", "connection":false}),
            json!({"sql":"SELECT 1", "read_only":false}),
        ] {
            assert!(argv("run_sql", &args).is_err());
        }
        let args = argv("run_sql", &json!({"file":"-report.sql"})).unwrap().0;
        assert_eq!(args, ["run", "--output", "json", "--", "-report.sql"]);
    }

    #[test]
    fn bad_frames_leave_the_next_request_intact() {
        let mut bytes = vec![b'x'; MAX_REQUEST + 20];
        bytes.extend_from_slice(b"\ninvalid\n{\"method\":\"ping\"}\n");
        bytes.extend_from_slice(br#"{"jsonrpc":"2.0","method":"ping","id":1}"#);
        let mut input = bytes.as_slice();
        for code in [-32600, -32700, -32600] {
            assert_eq!(frame(&mut input).unwrap().unwrap().unwrap_err()["error"]["code"], code);
        }
        assert_eq!(frame(&mut input).unwrap().unwrap().unwrap()["id"], 1);
        assert!(frame(&mut input).unwrap().is_none());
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
