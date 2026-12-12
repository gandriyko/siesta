[← Siesta](../README.md)

# Connections

Each connection is one JSON file in `~/.config/siesta/connections/`, named after the connection. The app's connection form writes it; you can also write it by hand.

```jsonc
// ~/.config/siesta/connections/dev-pg.json
{ "driver": "postgres", "host": "localhost", "port": 5432, "database": "app", "user": "app" }

// ~/.config/siesta/connections/prod-mysql.json
{ "driver": "mysql", "url": "mysql://ro@db.internal:3306/shop", "read_only": true, "protected": true }

// ~/.config/siesta/connections/notes.json
{ "driver": "sqlite", "database": "~/data/notes.db" }
```

## Keys

| Key | Meaning |
|---|---|
| `driver` | `postgres`, `mysql` (also MariaDB), `sqlite`, `elasticsearch` or `mongodb` |
| `url` | A connection URL; it fills the other keys (no password in it) |
| `host`, `port` | The server |
| `socket` | `true` (find the local Unix socket) or its path; Postgres and MySQL only; `ssl.mode` is ignored over a socket (no TLS, like libpq) |
| `ssh` | Reach the server through an SSH tunnel: `bastion`, `user@host`, `user@host:2222` (see [SSH tunnel](#ssh-tunnel)) |
| `database` | The default database; a file or the CLI can pick another. SQLite: the database file |
| `user` | The user name |
| `ssl` | `mode` (`disable`, `prefer`, `require`, `verify-ca`, `verify-full`), `ca`, `cert`, `key`. MySQL 5.7 has no TLS cipher in common with Siesta: it needs `disable` |
| `read_only` | Refuse writes (see below) |
| `protected` | Protected: confirm every write (see below) |
| `schema` | Postgres `search_path` |
| `init_sql` | SQL run when a session opens |
| `manual_commit` | `true`: in the app, changes wait for **Commit** ([Transactions](desktop-app.md#transactions)). SQL connections only; the CLI and AI agents ignore it |
| `statement_timeout_ms` | This connection's statement timeout in ms. It replaces the one from the settings (longer or shorter). `0` = no limit. Absent: from the settings (see below) |
| `color` | The colour of the connection's dot and banner |

`${env:SHOP_DB_HOST}` in any value reads the environment, which is handy in CI. `PG*` names don't resolve (see [Passwords](#passwords)): use another variable name. There is no `password` key: see [Passwords](#passwords).

Elasticsearch and MongoDB have a few keys of their own: see [Elasticsearch](elasticsearch.md) and [MongoDB](mongodb.md).

## SQLite

A SQLite connection is a database file on this computer. `.sql` files run on it like on any SQL connection: paging, filters, transactions, cell editing by primary key, export.

```jsonc
{ "driver": "sqlite", "database": "~/data/notes.db", "init_sql": "PRAGMA foreign_keys = ON" }
```

- **`database` is the file.** `~` is your home folder. A relative path starts at `~/.config/siesta/connections/`. `":memory:"` is an empty in-memory database for one session. A `"url": "sqlite:///path/to/file.db"` works too.
- **The file must exist.** Siesta never creates one, so a typo in the path is an error, not a new empty database. Create a file with `sqlite3 app.db 'VACUUM'`.
- **No server keys.** `host`, `port`, `socket`, `user`, `ssh`, `ssl` and `schema` don't apply: Siesta ignores them with a warning. There is no password.
- **No database picker.** The connection has one file; `-- @database` and `-d` don't change it. The schema is `main`, plus any `ATTACH`ed file.
- **Foreign keys are off,** as in the `sqlite3` shell. Turn them on with `init_sql`.
- **`read_only` opens the file read-only.** SQLite itself refuses every write.
- **Stop and the statement timeout** interrupt the statement inside SQLite.

## SSH tunnel

`"ssh"` reaches a server that only the SSH host can see. Siesta runs the system `ssh` and connects through it.

```jsonc
{ "driver": "postgres", "host": "db.internal", "port": 5432, "database": "app", "user": "app", "ssh": "deploy@bastion.example.com" }
```

- **Forms.** A `Host` from `~/.ssh/config` (`"bastion"`), `"user@host"`, `"user@host:2222"` or `"[2001:db8::1]:2222"`. `${env:NAME}` works. An empty value means no tunnel.
- **`host` and `port` are as the SSH server sees them.** `host` defaults to `localhost`, which is the SSH server itself.
- **Your SSH setup applies.** Keys, `ssh-agent`, hardware keys, `ProxyJump`, `IdentityFile` and `known_hosts` work as in a terminal. Siesta has no SSH code of its own.
- **No SSH password.** `ssh` runs with `BatchMode`, so it never asks. Use a key or the agent.
- **An unknown host key is an error.** Run `ssh <host>` once in a terminal and accept the key. Siesta never accepts a host key for you.
- **One tunnel is shared.** All sessions of one connection (files, the database list, Test, cancel) use one `ssh` process. It ends when the last session closes. The next run reopens a dead tunnel. Each CLI call starts its own.
- **Refused combinations.** `socket` with `ssh`. Postgres `verify-full` and MySQL `verify-identity`, because the certificate name never matches `127.0.0.1` (use `verify-ca`). MongoDB `mongodb+srv://` and several hosts (one host is fine), and MongoDB TLS that checks the server name (use `ssl.mode = require`). Elasticsearch keeps TLS verification when the URL has a host name; with an IP address in an `https` URL the certificate is checked against `127.0.0.1`, so use a host name there.

## Choosing a connection

- **Per file.** A file runs on the connection its `-- @connection dev-pg` line names. The top-right picker writes that line (as an edit you save or undo), so the choice travels with the file and the CLI sees it too. The picker lists every connection, grouped by kind (SQL, Elasticsearch, MongoDB). Connections of the wrong kind for the file are grey: you can't pick them, but their pencil still edits them. Hover the group's title to see why.
- **Per database.** `database` is only the default. The second picker writes `-- @database app_test`. The CLI takes `-d app_test`.

## Safety

| Flag | What it does |
|---|---|
| `"protected": true` | A red banner. Every statement that is not a plain read (DML, DDL, `SET`, …) asks for confirmation. `SELECT`, `SHOW` and `EXPLAIN` run freely. A statement stops after 60 s (`run.protected_statement_timeout_ms` in `settings.json`; `null` = only `run.statement_timeout_ms`). An agent cannot lift this bound. A connection's own `statement_timeout_ms` replaces this default, so you can allow long statements on one protected connection; an agent still cannot change it with SQL. |
| `"read_only": true` | Writes are refused before they reach the server. Postgres and MySQL sessions are also read-only on the server; a SQLite file opens read-only. |

The old name `prod` of the `protected` key, and the old `run.prod_statement_timeout_ms` setting (now `run.protected_statement_timeout_ms`), are still read. Siesta writes only the new names; `protected` wins if both are present.

Both flags are safety defaults, not a security boundary. For real protection, connect with a read-only database user.

An open transaction is asked about before a file or the app closes.

## Passwords

A password is never written in clear. Siesta does not read `~/.pgpass` or the `PG*` environment variables (`PGPASSWORD`, `PGHOST`, …): a connection is only what its file says.

1. Type it in the connection form, or run `siesta connections set-password NAME`.
2. Siesta stores it as `"password_enc": "v1:…"`, encrypted with XChaCha20-Poly1305 and bound to the connection name.
3. The key is random and lives in `~/.siesta/key` (mode 0600), away from the connection files.

- **The key is the secret.** Connection files can go to a dotfiles repo without it. If the key is lost, set the passwords again.
- **What this protects against:** screenshots, `grep`, backups and synced files without the key. It does not protect against malware running as your user, which can read the key too.
