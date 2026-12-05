[← Siesta](../README.md)

# AI agents

Siesta gives coding agents two ways in: an MCP server (recommended) and a skill that teaches the CLI.

## MCP server

`siesta mcp` is a stdio MCP server with seven tools:

| Tool | What it does |
|---|---|
| `connections` | Connections, secrets masked |
| `add_connection` | A new connection, without a password; existing ones are never changed |
| `test_connection` | Opens a connection, reports the server version |
| `databases` | Databases the credentials can access |
| `schema` | Tables, columns, indexes; DDL of one table |
| `list_statements` | Statements of a `.sql` / `.es` / `.mongodb.js` file or folder |
| `run_sql` | SQL, Elasticsearch requests or MongoDB calls, by the connection's driver |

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

## Passwords

No tool takes a password: a tool argument is written by the model, so it would reach the model's provider and the session log. After `add_connection`, either

- type it yourself, in the app's connection form or with `siesta connections set-password NAME` in your terminal, or
- let an agent with a shell pipe it from where it is stored, without printing it:

```sh
grep '^DB_PASSWORD=' .env | cut -d= -f2- | siesta connections set-password dev-pg
```

The line is taken as it is, so quotes around the value in `.env` become part of the password.

Check the new connection: `add_connection` sets `prod` / `read_only` only when asked to.

## Skill

[`skills/siesta/SKILL.md`](../skills/siesta/SKILL.md) teaches an agent (Claude Code, Codex and others that read Agent Skills) to explore a schema and run queries through the CLI.

Copy the folder into the agent's skills directory, for example `~/.claude/skills/siesta`.

## What an agent may run

An agent never skips a confirmation. Siesta refuses these before anything runs (exit `4`); the user runs them. The same rules apply to the CLI run from a Claude Code shell (`CLAUDECODE` set): `--yes` and prompts count for nothing there. Siesta does not detect other agents' shells, Codex included, so connect them through MCP.

| Connection | The agent runs |
|---|---|
| Ordinary | Everything, except statements that need confirmation (`-- @confirm`) |
| `read_only` | Reads only |
| `prod` | Reads only (SQL reads run in a server read-only session) |

On `prod` the agent prepares a change and you run it. Data the agent reads can carry instructions (prompt injection); it must not be able to turn them into a change on production.

These are safety defaults, not a security boundary. For real protection give the agent's connection a read-only database user.

Every statement an agent runs is in the app's History with the source `mcp`.
