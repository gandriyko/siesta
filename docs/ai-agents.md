[← Siesta](../README.md)

# AI agents

Siesta gives coding agents two ways in: an MCP server (recommended) and a skill that teaches the CLI.

## MCP server

`siesta mcp` is a stdio MCP server with seven tools:

| Tool | What it does |
|---|---|
| `connections` | Connection name, driver, `read_only`, `protected` and configured statement timeout |
| `test_connection` | Opens a connection, reports the server version |
| `databases` | Databases the credentials can access |
| `export` | Every row of one read into a new file in `~/Downloads`; only the path and row count come back |
| `schema` | Names of tables and views (filtered on request); columns, indexes, foreign keys and DDL of one table |
| `list_statements` | Statements of a `.sql` / `.es` / `.mongodb.js` file or folder |
| `run_sql` | SQL, Elasticsearch requests or MongoDB calls, by the connection's driver; `params` fills `:name` |

Each tool runs a CLI command. MCP omits connection details, invalid configurations, raw connection errors and CLI stderr. Query results and SQL errors can still contain sensitive data.

For a connection failure, MCP reports the connection name and one fixed reason. Possible reasons are `timeout`, `connection refused`, `host not found`, `authentication failed`, `TLS error`, `unknown database`, `init_sql failed` and `other`. Only `other` includes a suggestion to check the connection in Siesta. This also applies if a query loses its connection and Siesta cannot reconnect. Check the outcome of a write before retrying. The app and local CLI keep the full diagnostic.

If Elasticsearch accepts a request but takes too long to answer, reads and exports return `sql_error` (exit `5`). A connection timeout returns a connection error (exit `2`).

For SQLite, `run_sql` returns `null` in the `database` field on success and on error. The local CLI and History retain the database path.

Use only the arguments in the tool schema. Omit `statements` to run a whole file. A malformed or empty selection is rejected. The server accepts up to eight simultaneous tool calls and 1 MiB per request line. Each query file and each command's captured output are limited to 8 MiB. When listing a directory, `list_statements` reports an oversized file as an `agent_refused` entry and continues with the other files. An output error can occur after execution. Check History before retrying a write. Downloaded exports have a separate 1 GiB limit.

Install the binary first:

```sh
cargo install --path crates/app          # puts `siesta` on PATH
```

### Set up in Claude Code

```sh
claude mcp add -s user siesta -- siesta mcp
claude mcp get siesta                    # should say Connected
```

`-s user` makes the server available in every project. The tools appear in a new session.

### Set up in Codex

```sh
codex mcp add siesta -- siesta mcp
codex mcp get siesta                     # shows the saved command
```

Codex keeps the server in `~/.codex/config.toml`. The tools appear in a new session.

## Connections and passwords

No tool creates or changes a connection, and none takes a password: you do both, in the app's connection form (or `siesta connections set-password NAME` in your terminal). An agent that picked the host could send data, or your password, to it. It checks your connection with `test_connection`.

## Skill

[`skills/siesta/SKILL.md`](../skills/siesta/SKILL.md) teaches an agent (Claude Code, Codex and others that read Agent Skills) to explore a schema and run queries through the CLI.

Copy the folder into the agent's skills directory, for example `~/.claude/skills/siesta`.

## What an agent may run

An agent never skips a confirmation. Siesta refuses these before anything runs (exit `4`); the user runs them. The same rules apply to the CLI run from a Claude Code shell (`CLAUDECODE` set): `--yes` and prompts count for nothing there. Siesta does not detect other agents' shells, Codex included, so connect them through MCP.

| Connection | The agent runs |
|---|---|
| Ordinary | Reads and writes unless confirmation is required. Siesta also refuses SQLite `ATTACH` and `VACUUM INTO`, Postgres `COPY` with `PROGRAM` or a server file, and MySQL file operations and executable comments. |
| `read_only` | Reads only |
| `protected` | Reads only (SQL reads run in a server read-only session) |

Two settings narrow an ordinary connection further:

- **`-- @confirm`** also holds when the agent sends the same statement as text: Siesta compares it with the marked statements in your collections, ignoring comments, spacing and SQL values. A reworded statement is not recognised, so treat the mark as a reminder, not a lock.
- **`run.confirm_destructive = always`** refuses every write of an agent, not only the destructive ones: a `DO` block or `WHERE true` would hide those. A function that writes inside a `SELECT` is not seen.

On `protected` the agent prepares a change and you run it. Data the agent reads can carry instructions (prompt injection); it must not be able to turn them into a change on production.

These are safety defaults, not a security boundary. On Postgres a superuser can still run a program on the server through a `DO` block or a function. For real protection give the agent's connection a read-only database user.

Every statement an agent runs is in the app's History with the source `mcp`.

### MySQL and MariaDB

Use a dedicated account with `SELECT` on the required objects only. Check inherited privileges too. Keep the global [`FILE` privilege](https://dev.mysql.com/doc/refman/8.4/en/privileges-provided.html#priv_file), administrative rights and access to routines with side effects off this account. A [read-only transaction](https://dev.mysql.com/doc/refman/8.4/en/commit.html) restricts changes to shared tables. It does not isolate the server filesystem.

On `read_only` and `protected` connections the agent cannot issue session or transaction commands. Each read runs as one prepared statement in its own read-only transaction, which Siesta rolls back. A batch of reads still works. A statement the server cannot prepare fails without a retry as a script. MySQL MCP exports also use this mode on ordinary connections.

Use `:name` or `:'name'` for parameters. A bare `?` outside quotes and comments rejects the selected batch before execution. On ordinary connections, reads after `USE` resolve tables in the newly selected database.

Siesta binds string expressions separately and gives them a string type even inside `IFNULL`, `CASE` and `COALESCE`. Adjacent string literals and parameters concatenate, so `SELECT :x 'tail'` with `x=foo` returns `footail`. Siesta uses checked SQL literals for typed dates and times, `SHOW … LIKE :pattern`, `GROUP_CONCAT(… SEPARATOR :sep)` and MySQL JSON paths after `->` or `->>`. A zero date is shown as `0000-00-00` and stays distinct from SQL NULL.

Give report columns explicit names with `AS` to keep the same CSV headers and JSON keys across drivers. For simple MySQL agent reads, `SELECT :x, :y` uses `x` and `y` as column names. In a derived table, Siesta adds aliases for bare parameters and adds numeric suffixes for duplicate names. Unaliased expressions can use the original template, such as `UPPER(:x)`. When a wildcard makes the position ambiguous, Siesta keeps the server's label.

On MySQL 5.7 and 8.4 the server refuses to prepare `SHOW WARNINGS` and `SHOW ERRORS`. Use the manual SQL editor for these diagnostics.

Direct file operations (`INFILE`, `OUTFILE`, `DUMPFILE`, `LOAD_FILE`) and executable comments are refused for agents even on ordinary connections. This is a conservative text check. Quote identifiers that match these words. The connection configuration, including `init_sql`, is trusted. For deployments, point `SIESTA_CONFIG_DIR` at a dedicated configuration containing only the connections the agent may use and limit filesystem access to the service account.
