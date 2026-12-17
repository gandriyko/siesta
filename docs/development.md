[← Siesta](../README.md)

# Development

## Crates

| Crate | What it holds |
|---|---|
| `app` | The GPUI desktop app (and the `siesta` binary) |
| `cli` | CLI commands and the MCP server |
| `sql-split` | Statement splitting and safety checks: SQL, Elasticsearch requests, MongoDB calls |
| `db-conn` | Connection files, encrypted passwords |
| `db-exec` | Sessions (sqlx with bundled SQLite, Elasticsearch over HTTP, the MongoDB driver), paging, schema, history |
| `settings` | `settings.json` |
| `workspace` | Central folder scan, UI state |

## Tests

```sh
cargo test --workspace          # unit and GUI tests, SQLite integration tests (a temp file, no Docker)
scripts/test-db.sh              # integration tests on Postgres, MariaDB, MySQL 5.7, Elasticsearch and MongoDB in Docker
scripts/test-db.sh --down       # stop the containers
```

`scripts/test-db.sh` also starts an sshd for the tunnel tests. `SIESTA_SSH_CONFIG=<file>` makes Siesta run `ssh -F <file>`, so tests use their own SSH config instead of `~/.ssh/config`.

## Build

```sh
scripts/bundle-macos.sh         # target/release/Siesta.app (--install copies it to /Applications)
cargo install --path crates/app # the siesta binary on PATH
scripts/clean-target.sh         # free the space target/ takes (--release or --profile dev for one profile)
```

Cargo never removes old builds from `target/`: every change to the code, dependencies or features adds new ones, so it grows by tens of GB in a few weeks. Run `scripts/clean-target.sh` from time to time. The next build compiles everything again (a few minutes, nothing is downloaded).

The bundle's build number (`CFBundleVersion`) is the git commit count, also shown in About Siesta next to the build date; the version comes from `crates/app/Cargo.toml`.

## Design

The principles and decisions behind the design are in [the specification](../SPEC.md). Siesta is a sibling of [Respite](https://github.com/gandriyko/respite), a text-first REST client built the same way.
