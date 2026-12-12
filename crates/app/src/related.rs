//! "Related rows" of the selected cell: the row a foreign key points at, and the rows of other
//! tables that point at this one. Each opens as a `SELECT … WHERE` in the file, under the current
//! statement, as the DB tab does. The server says which table a column comes from
//! ([`db_exec::Source`]), the cached schema which keys there are.

use std::{path::PathBuf, rc::Rc};

use db_exec::{ForeignKey, Schema, Source, Value};
use gpui::{Context, Window};
use gpui_component::{WindowExt as _, input::RopeExt as _};
use sql_split::{Dialect, Kind};

use crate::{
    Siesta,
    complete::{ident, needs_prefix, qualified},
    format::literal,
    palette::Item,
    results::Tab,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    /// `→ users` (this row points there) or `← orders` (its rows point here).
    pub label: String,
    /// `id = 5`
    pub detail: String,
    pub sql: String,
}

/// Where the keys of `row` lead: those with the column `col` in them, else those of the whole row.
/// A key counts only when all its columns are in the result and none is NULL.
pub fn links(d: Dialect, schema: &Schema, default: Option<&str>, src: &Source, row: &[Value], col: usize) -> Vec<Link> {
    let mut found: Vec<(bool, Link)> = vec![];
    for (ti, table) in src.tables.iter().enumerate() {
        // The result column of a table column. The selected one is meant when the name repeats
        // (a self-join); any other repeated name could belong to another row.
        let at = |name: &String| -> Option<usize> {
            let is = |c: &Option<(usize, String)>| c.as_ref().is_some_and(|(i, n)| *i == ti && n == name);
            if src.columns.get(col).is_some_and(is) {
                return Some(col);
            }
            let mut all = src.columns.iter().enumerate().filter(|(_, c)| is(c)).map(|(i, _)| i);
            all.next().filter(|_| all.next().is_none())
        };
        let mut add = |arrow: &str, sch: &str, name: &str, here: &[String], there: &[String]| {
            let Some(cells) = here.iter().map(at).collect::<Option<Vec<usize>>>() else { return };
            let Some(values) = cells.iter().map(|&i| row.get(i).filter(|v| **v != Value::Null)).collect::<Option<Vec<_>>>() else { return };
            let cond = there.iter().zip(values).map(|(c, v)| format!("{} = {}", ident(d, c), literal(v, d))).collect::<Vec<_>>().join(" AND ");
            let name = qualified(d, sch, name, needs_prefix(schema, sch, default));
            let link = Link { label: format!("{arrow} {name}"), sql: format!("SELECT * FROM {name} WHERE {cond}"), detail: cond };
            if !found.iter().any(|(_, l)| *l == link) {
                found.push((cells.contains(&col), link));
            }
        };
        let tables = || schema.schemas.iter().flat_map(|s| s.tables.iter().map(move |t| (s.name.as_str(), t)));
        for (_, t) in tables().filter(|(s, t)| *s == table.schema && t.name == table.name) {
            for ForeignKey { columns, ref_schema, ref_table, ref_columns, .. } in &t.foreign_keys {
                add("→", ref_schema, ref_table, columns, ref_columns);
            }
        }
        for (s, t) in tables() {
            for f in t.foreign_keys.iter().filter(|f| f.ref_schema == table.schema && f.ref_table == table.name) {
                add("←", s, &t.name, &f.ref_columns, &f.columns);
            }
        }
    }
    let mine = found.iter().any(|(m, _)| *m);
    found.into_iter().filter(|(m, _)| *m || !mine).map(|(_, l)| l).collect()
}

impl Siesta {
    /// F4 / "Related rows…" on the selected cell (the highlighted field of the Record tab): one
    /// place opens at once, several are offered in a list.
    pub(crate) fn related_rows(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(key) = self.shown_key(cx) else { return };
        let Some((done, tab)) = self.store.entries.get(&key).and_then(|e| Some((e.done.clone()?, e.tab))) else { return };
        if !done.dialect().is_sql() || done.kind != Kind::Query {
            return window.push_notification("Only the rows of a SELECT have related rows", cx);
        }
        let cell = if tab == Tab::Record { Some((self.record_row(cx), self.record_col(cx))) } else { self.ui.table.read(cx).selected_cell() };
        let row = cell.and_then(|(r, _)| self.with_row(r, cx, |_, _, v| v.to_vec()));
        let Some((row, (_, col))) = row.zip(cell) else { return window.push_notification("Select a cell first", cx) };
        // The statement goes into the file and runs on the file's connection: it must be the result's.
        let Some(d) = self.docs.iter().find(|d| *d.path == key.0) else { return };
        let Some(conn) = d.effective_connection().filter(|c| c.name == done.conn && c.database == done.database) else {
            return window.push_notification(format!("This result is from {}, not the file's connection now: run it again", done.label()), cx);
        };
        let default = d.lang.borrow().default_schema.clone();
        let Some(schema) = d.schema_key().and_then(|k| self.schemas.borrow().schemas.get(&k).cloned()) else {
            return window.push_notification("The schema is not loaded yet", cx);
        };
        let source = self.source_job(&key.0, &done.conn, conn, done.text.clone());
        cx.spawn_in(window, async move |this, cx| {
            let source = source.await.map_err(|e| e.to_string()).and_then(|r| r.map_err(|e| e.to_string()));
            this.update_in(cx, |this, window, cx| match source {
                Ok(src) => this.offer_links(key.0, links(done.dialect(), &schema, default.as_deref(), &src, &row, col), window, cx),
                Err(e) => window.push_notification(format!("The server could not describe the statement: {e}"), cx),
            })
            .ok();
        })
        .detach();
    }

    fn offer_links(&mut self, path: PathBuf, mut links: Vec<Link>, window: &mut Window, cx: &mut Context<Self>) {
        match links.len() {
            0 => window.push_notification("No foreign key leads from this row (its columns must be in the result and not NULL)", cx),
            1 => self.open_link(&path, &links.remove(0).sql, window, cx),
            _ => {
                let items = links
                    .into_iter()
                    .map(|l| {
                        let (path, sql) = (path.clone(), l.sql);
                        Item { label: l.label, detail: l.detail, run: Rc::new(move |this, window, cx| this.open_link(&path, &sql, window, cx)) }
                    })
                    .collect();
                self.open_picker("Related rows…", items, window, cx);
            }
        }
    }

    /// Puts `sql` under the statement at the cursor and runs it; one already in the file is reused.
    pub(crate) fn open_link(&mut self, path: &std::path::Path, sql: &str, window: &mut Window, cx: &mut Context<Self>) {
        // The user went to another file while the server answered.
        let Some(ix) = self.current.filter(|&i| *self.docs[i].path == *path) else { return };
        // A pinned result would hide the new one.
        self.ui.pinned = None;
        let src = self.docs[ix].editor.read(cx).value().to_string();
        let there = self.docs[ix].file.statements.iter().find(|s| s.text(&src) == sql).map(|s| s.range.start);
        match there {
            Some(at) => {
                self.docs[ix].editor.update(cx, |s, cx| {
                    let p = s.text().offset_to_position(at);
                    s.set_cursor_position(p, window, cx);
                    s.focus(window, cx);
                });
                self.docs[ix].sync_active(cx);
            }
            None if !self.insert_statement(sql, window, cx) => return,
            None => {}
        }
        self.run_current(window, cx);
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::{Link, links};
    use db_exec::{ForeignKey, Schema, SchemaNode, Source, SourceTable, Table, TableKind, Value};
    use sql_split::Dialect::Postgres as PG;

    fn fk(cols: &[&str], table: &str, refs: &[&str]) -> ForeignKey {
        let v = |l: &[&str]| l.iter().map(|s| s.to_string()).collect();
        ForeignKey { name: "k".into(), columns: v(cols), ref_schema: "public".into(), ref_table: table.into(), ref_columns: v(refs) }
    }

    fn schema() -> Schema {
        let t = |name: &str, foreign_keys| Table { name: name.into(), kind: TableKind::Table, columns: vec![], indexes: vec![], foreign_keys };
        Schema {
            schemas: vec![
                SchemaNode { name: "audit".into(), tables: vec![t("log", vec![fk(&["order_id"], "orders", &["id"])])] },
                SchemaNode {
                    name: "public".into(),
                    tables: vec![
                        t("users", vec![fk(&["boss_id"], "users", &["id"])]),
                        t("orders", vec![fk(&["user_id"], "users", &["id"]), fk(&["shop", "region"], "Shops", &["no", "area"])]),
                    ],
                },
            ],
        }
    }

    fn source(table: &str, cols: &[Option<&str>]) -> Source {
        Source { columns: cols.iter().map(|c| c.map(|c| (0, c.to_string()))).collect(), tables: vec![SourceTable { schema: "public".into(), name: table.into(), primary_key: vec![] }] }
    }

    fn sql(l: &[Link]) -> Vec<&str> {
        l.iter().map(|l| l.sql.as_str()).collect()
    }

    #[test]
    fn keys_of_the_cell_then_of_the_row() {
        let s = schema();
        let src = source("orders", &[Some("id"), Some("user_id"), Some("shop"), Some("region"), None]);
        let row = [Value::Int(7), Value::Int(5), Value::Int(1), Value::Text("o'x".into()), Value::Int(0)];
        let go = |col, row: &[Value]| links(PG, &s, Some("public"), &src, row, col);
        let l = go(1, &row);
        assert_eq!(l, [Link { label: "→ users".into(), detail: "id = 5".into(), sql: "SELECT * FROM users WHERE id = 5".into() }]);
        // Rows that point here, with the prefix a table outside the default schema needs.
        assert_eq!(sql(&go(0, &row)), ["SELECT * FROM audit.log WHERE order_id = 7"]);
        // A composite key takes all its columns.
        assert_eq!(sql(&go(3, &row)), ["SELECT * FROM \"Shops\" WHERE no = 1 AND area = 'o''x'"]);
        // A cell without a key: everything the row has.
        assert_eq!(go(4, &row).len(), 3);
        // NULL leads nowhere.
        let null = [Value::Null, Value::Null, Value::Int(1), Value::Null, Value::Int(0)];
        assert!(go(1, &null).is_empty());
        assert!(links(PG, &s, None, &source("orders", &[Some("shop")]), &[Value::Int(1)], 0).is_empty(), "half of a key");
    }

    #[test]
    fn a_self_join_follows_the_selected_column() {
        let s = schema();
        // `SELECT e.id, e.boss_id, m.id FROM users e JOIN users m …`: both `id` are `users.id`.
        let src = source("users", &[Some("id"), Some("boss_id"), Some("id")]);
        let row = [Value::Int(1), Value::Int(2), Value::Int(3)];
        assert_eq!(sql(&links(PG, &s, Some("public"), &src, &row, 2)), ["SELECT * FROM orders WHERE user_id = 3", "SELECT * FROM users WHERE boss_id = 3"].iter().rev().copied().collect::<Vec<_>>());
        assert_eq!(sql(&links(PG, &s, Some("public"), &src, &row, 1)), ["SELECT * FROM users WHERE id = 2"]);
    }
}
