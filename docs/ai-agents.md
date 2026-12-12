[← Siesta](../README.md)

# AI agents

Siesta gives coding agents two ways in: an MCP server (recommended) and a skill that teaches the CLI.

## MCP server

`siesta mcp` is a stdio MCP server with seven tools:

| Tool | What it does |
|---|---|
| `connections` | Connections, secrets masked |
| `test_connection` | Opens a connection, reports the server version |
| `databases` | Databases the credentials can access |
| `export` | Every row of one read into a new file in `~/Downloads`; only the path and row count come back |
| `schema` | Names of tables and views (filtered on request); columns, indexes, foreign keys and DDL of one table |
| `list_statements` | Statements of a `.sql` / `.es` / `.mongodb.js` file or folder |
| `run_sql` | SQL, Elasticsearch requests or MongoDB calls, by the connection's driver; `params` fills `:name` |

Each tool runs the CLI command with JSON output, so the results, masking and exit codes are the same. Nothing opens on screen.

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
| Ordinary | Everything, except statements that need confirmation (`-- @confirm`) and those that leave the connection: SQLite `ATTACH` and `VACUUM INTO`, Postgres `COPY` with `PROGRAM` or a server file |
| `read_only` | Reads only |
| `protected` | Reads only (SQL reads run in a server read-only session) |

Two settings narrow an ordinary connection further:

- **`-- @confirm`** also holds when the agent sends the same statement as text: Siesta compares it with the marked statements in your collections, ignoring comments, spacing and SQL values. A reworded statement is not recognised, so treat the mark as a reminder, not a lock.
- **`run.confirm_destructive = always`** refuses every write of an agent, not only the destructive ones: a `DO` block or `WHERE true` would hide those. A function that writes inside a `SELECT` is not seen.

On `protected` the agent prepares a change and you run it. Data the agent reads can carry instructions (prompt injection); it must not be able to turn them into a change on production.

These are safety defaults, not a security boundary. On Postgres a superuser can still run a program on the server through a `DO` block or a function. For real protection give the agent's connection a read-only database user.

Every statement an agent runs is in the app's History with the source `mcp`.
