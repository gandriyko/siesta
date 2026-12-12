[← Siesta](../README.md)

# Desktop app

<img src="screenshot.png" width="900" alt="Siesta: the sidebar with connections and query files, a Postgres query in the editor, its rows in the result table">

## The window

| Part | What it does |
|---|---|
| **Sidebar → Files** | **CONNECTIONS** (each connection and its databases) and **FILES** (your query files) |
| **Sidebar → DB** | The connection's schemas, tables, columns, indexes and foreign keys |
| **Editor** | One tab per file; the statement under the cursor is highlighted, a ▶ next to its line runs it |
| **Pickers (top right)** | The file's connection and database |
| **Result panel** | The last result of each statement: Plan (EXPLAIN), Table, Record, JSON, Raw, Messages, Query |

Open tabs and cursors come back on the next launch.

## Files

- **CONNECTIONS** lists every connection. A click shows its databases; `+` adds a connection. A right click on one offers **Edit…** and **Delete…**.
- **A double click on a database** (or on a connection) opens its file: a file of the collections whose `-- @connection` and `-- @database` lines name it (the most recently used one). Without one, a new tab opens with those two lines. The tab is not saved yet: <kbd>⌘</kbd> <kbd>S</kbd> asks for its name, and closing it asks whether to save it.
- **FILES** is the folder `~/.config/siesta/collections`, with subfolders. Every file lives there. Each file shows where it runs: the connection's dot and `connection · database` (red when the connection doesn't exist). Its header buttons import files (copied in), make a new file or a new folder. A right click on a file offers **Rename…** and **Move to Trash**; on a folder also **New File…**, **New Folder…** and **Import Files…** in it.
- **Import** (**File → Import…**, <kbd>⌘</kbd> <kbd>O</kbd>), dropping files on the window and `siesta report.sql:12` all copy a file from elsewhere into the collections and open the copy.
- Siesta lists `.sql`, `.es` ([Elasticsearch](elasticsearch.md)) and `.mongodb.js` ([MongoDB](mongodb.md)) files.

## Running

- <kbd>⌘</kbd> <kbd>Enter</kbd> runs the statement under the cursor, or the selection.
- A file runs on the connection its `-- @connection NAME` line names. The connection picker writes that line for you. See [Connections](connections.md).
- Errors from the server are underlined at their position.
- Completion after `JOIN` offers the tables linked by a foreign key with their condition, after `ON` the condition alone.
- A statement with [query parameters](cli.md#query-parameters) (`:name`) asks for their values before it runs. The dialog starts with the values last used in that file (until the app quits; names like `password` or `token` are masked and not kept; History hides them too, but the confirmation dialog and the Query tab show the SQL that runs, values included).

## Transactions

By default every statement takes effect at once, as in `psql`. `BEGIN` opens a transaction by hand.

With **Manual commit** on a connection (its form, or `"manual_commit": true`) the first change opens a transaction. Reads and `SET` don't.

- While a transaction is open, the result header shows **TX ●**, **Commit** and **Rollback**. They are also in the **Run** menu and the command palette.
- Cells saved in Edit mode wait for **Commit** too.
- Closing the file, disconnecting and quitting ask first. If the commit fails, the file stays open.
- If a statement fails in an open Postgres transaction, only **Rollback** is left. Siesta says so instead of committing nothing.
- Statements that can't be rolled back take effect at once, and Messages says so: `VACUUM`, `CREATE DATABASE`, `CREATE INDEX CONCURRENTLY`, and all DDL on MySQL / MariaDB. With an open transaction Siesta refuses them until you end it.
- A `SELECT` that calls a function which writes does not open a transaction.

## Results

- **Paging, sorting and filters** run on the server, for any query. Filter syntax: `text` (contains), `=42`, `!=0`, `>10`, `<=2026-01-01`, `null`, `!null`, `a,b,c` (one of).
- **Count all** counts the rows of the whole query.
- **Plan** shows `EXPLAIN` output as a collapsible tree (Postgres text and `FORMAT JSON`, MySQL `FORMAT=TREE` / `EXPLAIN ANALYZE`): estimated and actual rows, time and loops, and each node's share of the time (or of the estimated cost without `ANALYZE`). The slowest node is highlighted. Other `EXPLAIN` output (MariaDB, `FORMAT=JSON` on MySQL / MariaDB) stays a table.
- **Record** shows the row selected in the table as a list of fields: name, type and value, for results too wide to read across. <kbd>↑</kbd> / <kbd>↓</kbd> go to the previous / next row, <kbd>Enter</kbd> or a double click opens a field, <kbd>⌘</kbd> <kbd>C</kbd> copies it. In Edit mode a JSON, long text or binary value opens there in its editing window; short values are edited in the Table.
- **Columns.** A right click on a heading pins the column to the left, where it stays while the table scrolls, or hides it. A pinned heading has a pin; a click on it unpins. The columns button in the result header lists them all with a search, **Hide all** (pinned ones stay, and one column at least) and **Show all**; with a search typed they act on what it found. The button shows how many are pinned and hidden. The Record tab follows. Copy and Export keep every column. Statements of one file with the same columns share the choice. It is there after a restart too.
- **Related rows** (<kbd>F4</kbd>, or a right click on a cell) follows the foreign keys of the selected cell: the row it points at, and the rows of other tables that point at it. The `SELECT` goes into the file under the current statement and runs. Several places are offered in a list. Postgres, MySQL / MariaDB and SQLite.
- **JSON** shows the page as foldable JSON with a JSONPath filter (`$[*].user.address.city`).
- **Raw** shows the server's own JSON (Elasticsearch and MongoDB only).
- **Cell values:** JSON / JSONB is shown as JSON, with a preview on hover; a double click opens the value with search.
- **Copy** the page as TSV, JSON or `INSERT`.
- **Export** writes every row to a CSV, JSON or JSON Lines file: the read runs again on the same session, with the shown sort and filters, and rows stream to disk. **Stop** cancels it and leaves no file. The statement timeout applies. What can't run again (rows returned by a write, a page of an Elasticsearch scroll) exports as fetched. MongoDB exports as JSON / JSON Lines. A CSV opened in a spreadsheet may read a cell starting with `=` as a formula.
- **Edit** changes cells of a Postgres / MySQL / SQLite table and writes `UPDATE … WHERE <primary key>` after you confirm.

## Import CSV

Right-click a table in the **DB** tab and pick **Import CSV…**. Postgres, MySQL / MariaDB and SQLite.

- Siesta finds the delimiter and matches the columns by name, without a header by position. Change any of them in the dialog, or skip a column.
- Empty cells become `NULL`, in a `NOT NULL` column an empty text. Table columns you don't fill keep their defaults.
- **All rows or none.** If a row fails, the message names its line in the file and nothing is imported. **Stop** undoes everything too.
- In an open transaction, or with [Manual commit](#transactions), the rows wait for **Commit**.
- A `protected` connection asks first, a `read_only` one refuses.
- The file must be UTF-8. The table must exist.
- The connection's statement timeout applies. In Postgres it covers the whole import.

## History

Every run is stored: statement, connection, time, duration, rows or error. Never the data. Runs from the app, the CLI (`cli`) and AI agents (`mcp`) are all there. <kbd>⌘</kbd> <kbd>Y</kbd> opens the list; you can insert or rerun any entry.

## Shortcuts

| Shortcut | Action |
|---|---|
| <kbd>⌘</kbd> <kbd>Enter</kbd> | Run the statement under the cursor (or the selection) |
| <kbd>⌘</kbd> <kbd>⇧</kbd> <kbd>Enter</kbd> | Run every statement in the file |
| <kbd>⌘</kbd> <kbd>.</kbd> | Cancel the running statement |
| <kbd>⌘</kbd> <kbd>⌥</kbd> <kbd>L</kbd> | Run the last statement again |
| <kbd>⌘</kbd> <kbd>⌥</kbd> <kbd>E</kbd> | Pick the connection |
| <kbd>⌘</kbd> <kbd>Y</kbd> | History |
| <kbd>⌘</kbd> <kbd>P</kbd> / <kbd>⌘</kbd> <kbd>⇧</kbd> <kbd>O</kbd> | Go to file / statement |
| <kbd>⌘</kbd> <kbd>⇧</kbd> <kbd>P</kbd> | Command palette |
| <kbd>⌥</kbd> <kbd>↑</kbd> / <kbd>⌥</kbd> <kbd>↓</kbd> | Previous / next statement |
| <kbd>⇧</kbd> <kbd>⌥</kbd> <kbd>F</kbd> | Format the statement under the cursor, or the selection (<kbd>⌘</kbd> <kbd>A</kbd> first for the whole file); also the button next to the connection picker |
| <kbd>⌘</kbd> <kbd>J</kbd> | Toggle the result panel |
| <kbd>⌘</kbd> <kbd>⌥</kbd> <kbd>F</kbd> | Column filters |
| <kbd>F4</kbd> | Related rows of the selected cell |
| <kbd>⌘</kbd> <kbd>[</kbd> / <kbd>⌘</kbd> <kbd>]</kbd> | Previous / next page of results |
| <kbd>⌘</kbd> <kbd>B</kbd> | Toggle the sidebar |
| <kbd>⌘</kbd> <kbd>,</kbd> | Settings |

Change them in `~/.config/siesta/keymap.json`. VS Code and JetBrains keymaps are built in.
