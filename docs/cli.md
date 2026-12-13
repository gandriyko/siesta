[← Siesta](../README.md)

# CLI

The desktop app and the CLI are one binary: `siesta` with no arguments opens the app, with a command it runs in the terminal. A file path (`siesta q.sql`) opens the app with that file. Any other word is a CLI call: a mistyped command gets an error with the nearest command (`siesta connection` suggests `connections`). Every command has `--help`.

## Commands

| Command | What it does |
|---|---|
| `siesta list [PATH]` | Statements of a file or folder: file, line, name, first line |
| `siesta run FILE [STATEMENTS]…` | Run statements of a file (all of them, in order, when none are named) |
| `siesta exec [SQL]` | Run SQL from an argument or stdin |
| `siesta export [FILE] [STATEMENT]` | Every row of one read (`--format csv\|json\|jsonl`) to stdout, or with `--download NAME` to a new file in `~/Downloads`; `--sql` instead of a file |
| `siesta schema [TABLE]` | Tables, columns, indexes and foreign keys; `--names` lists names only, `--filter TEXT` narrows them, `--ddl` prints `CREATE TABLE` |
| `siesta connections` | Connections, secrets masked |
| `siesta connections test NAME` | Open a connection and show the server version |
| `siesta connections databases NAME` | Databases the credentials can access |
| `siesta connections set-password NAME` | Store a password, encrypted |
| `siesta mcp` | MCP server for AI agents (see [AI agents](ai-agents.md)) |

Statements are addressed by `-- @name`, `:LINE` (any line of the statement) or `#N`.

## Examples

```sh
siesta run reports.sql users_by_day --output json         # machine-readable (the default when piped)
siesta exec -c dev-pg 'SELECT count(*) FROM users'        # no file needed
siesta exec -c dev-pg -d app_test 'SELECT current_database()'
siesta exec -c prod-mysql --read-only 'SELECT 1'          # writes are refused (exit 4)
siesta run cleanup.sql                                     # on protected, non-read statements ask [y/N]
siesta schema -c dev-pg users                             # columns before writing a query
```

## Flags

| Flag | Meaning |
|---|---|
| `-c`, `--connection NAME` | The connection (`run` defaults to the file's `-- @connection`) |
| `-d`, `--database NAME` | Another database on that server |
| `--output` | `table`, `json`, `jsonl` or `csv` |
| `--max-rows N` | Rows per statement (default 100) |
| `--param NAME=VALUE` | Value of a query parameter (repeatable) |
| `--read-only` | Refuse writes |
| `--yes` | Skip confirmations; on a `protected` connection only in a terminal |

## Query parameters

```sql
-- @name orders
SELECT * FROM orders WHERE status = :'status' AND total > :min LIMIT :n;
```

```sh
siesta run shop.sql orders --param status=new --param min=100 --param n=20
```

The syntax is psql's, so `psql -v status=new -v min=100 -v n=20 -f shop.sql` runs the same file (the `mysql` client has no such variables). Siesta uses validated literals. For MySQL and MariaDB reads by an agent, it binds string values separately in the prepared statement. In a terminal a missing value is asked for.

JSON follows the `siesta.run/v1` shape; JSON / JSONB values stay nested.

## Exit codes

| Code | Meaning |
|---|---|
| `0` | OK |
| `2` | Connection error |
| `3` | Parse error, unknown connection or statement, a file on a connection of the other kind |
| `4` | Refused: confirmation needed, or a write on a read-only connection |
| `5` | Error from the server |
