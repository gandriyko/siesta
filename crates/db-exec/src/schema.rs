//! Database structure from `information_schema` (plus `pg_index` for Postgres indexes; SQLite's
//! `pragma_*` table functions), and table DDL.
//!
//! [`Schema`] is plain serde data: the GUI's DB tab, autocomplete, the on-disk cache and
//! `siesta schema` all read it.

use serde::{Deserialize, Serialize};
use sql_split::{Dialect, Kind};

use crate::{DbError, Page, Session, Value, quote_ident};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Schema {
    /// Sorted by name. Postgres: every non-system schema; MySQL: the current database, or all
    /// non-system databases when the connection has none; SQLite: `main` and attached files.
    pub schemas: Vec<SchemaNode>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchemaNode {
    pub name: String,
    pub tables: Vec<Table>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TableKind {
    Table,
    View,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Table {
    pub name: String,
    pub kind: TableKind,
    pub columns: Vec<ColumnInfo>,
    pub indexes: Vec<Index>,
    /// Keys of this table pointing at others; empty for views, Elasticsearch and MongoDB.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub foreign_keys: Vec<ForeignKey>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColumnInfo {
    pub name: String,
    /// Postgres: `integer`, `character varying`, `jsonb`; MySQL: `int(11)`, `varchar(255)`.
    pub data_type: String,
    pub nullable: bool,
    pub primary_key: bool,
    /// 1-based position in the table.
    pub ordinal: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Index {
    pub name: String,
    pub columns: Vec<String>,
    pub unique: bool,
    pub primary: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForeignKey {
    /// Empty on SQLite, which does not report it.
    pub name: String,
    pub columns: Vec<String>,
    pub ref_schema: String,
    pub ref_table: String,
    /// Pairs with `columns`.
    pub ref_columns: Vec<String>,
}

impl Schema {
    /// `table` or `schema.table`. A bare name must be unambiguous across schemas, or the first
    /// match wins (schemas are sorted).
    pub fn find(&self, name: &str) -> Option<(&str, &Table)> {
        let (schema, table) = match name.split_once('.') {
            Some((s, t)) => (Some(s), t),
            None => (None, name),
        };
        self.schemas
            .iter()
            .filter(|s| schema.is_none_or(|q| q == s.name))
            .find_map(|s| s.tables.iter().find(|t| t.name == table).map(|t| (s.name.as_str(), t)))
    }
}

const MY_SYSTEM: &str = "'mysql','information_schema','performance_schema','sys'";

pub(crate) fn text(v: &Value) -> String {
    v.display()
}

fn flag(v: &Value) -> bool {
    match v {
        Value::Bool(b) => *b,
        Value::Int(i) => *i != 0,
        other => matches!(other.display().as_str(), "t" | "true" | "1" | "YES"),
    }
}

fn int(v: &Value) -> u32 {
    match v {
        Value::Int(i) => *i as u32,
        other => other.display().parse().unwrap_or(0),
    }
}

/// SQL string literal (`'` doubled; MySQL also needs `\` doubled).
pub(crate) fn lit(d: Dialect, s: &str) -> String {
    let s = s.replace('\'', "''");
    format!("'{}'", if d == Dialect::MySql { s.replace('\\', "\\\\") } else { s })
}

/// Whether a MySQL / MariaDB database is a server-internal one (listed last, shown muted).
pub fn is_system_database(name: &str) -> bool {
    ["information_schema", "mysql", "performance_schema", "sys"].contains(&name)
}

impl Session {
    /// Databases the credentials can connect to. Postgres: not templates, `allowconn`, `CONNECT`
    /// privilege; MySQL / MariaDB: `SHOW DATABASES` with the system ones last.
    pub async fn databases(&mut self) -> Result<Vec<String>, DbError> {
        if matches!(self.dialect(), Dialect::Elastic | Dialect::Sqlite) {
            return Ok(Vec::new());
        }
        if let crate::Conn::Mongo(m) = &self.conn {
            return m.databases(&self.spec).await;
        }
        if self.dialect() == Dialect::Postgres {
            let q = "SELECT datname::text FROM pg_database WHERE NOT datistemplate AND datallowconn AND has_database_privilege(datname, 'CONNECT') ORDER BY 1";
            return Ok(self.catalog(q).await?.iter().map(|r| text(&r[0])).collect());
        }
        let mut names: Vec<String> = self.catalog("SHOW DATABASES").await?.iter().map(|r| text(&r[0])).collect();
        names.sort_by_key(|n| (is_system_database(n), n.clone()));
        Ok(names)
    }

    /// Reads the whole structure with five catalog queries.
    pub async fn schema(&mut self) -> Result<Schema, DbError> {
        if let crate::Conn::Es(es) = &self.conn {
            // One node: indices as tables, mapping fields (dotted paths) as columns.
            let tables = es
                .mappings()
                .await?
                .into_iter()
                .map(|(name, fields)| Table {
                    name,
                    kind: TableKind::Table,
                    columns: fields.into_iter().enumerate().map(|(i, (name, data_type))| ColumnInfo { name, data_type, nullable: true, primary_key: false, ordinal: i as u32 + 1 }).collect(),
                    indexes: vec![], foreign_keys: vec![],
                })
                .collect();
            return Ok(Schema { schemas: vec![SchemaNode { name: "indices".into(), tables }] });
        }
        if let crate::Conn::Mongo(m) = &self.conn {
            // One node, the session's database: collections with sampled fields and indexes.
            return Ok(Schema { schemas: vec![SchemaNode { name: m.db.clone(), tables: m.collections(&self.spec).await? }] });
        }
        let pg = self.dialect() == Dialect::Postgres;
        let (tables, columns, indexes, foreign) = if self.dialect() == Dialect::Sqlite {
            // `temp` holds this session's own temporary tables; `sqlite_*` are internal.
            let t = "SELECT schema, name, type FROM pragma_table_list WHERE schema <> 'temp' AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\' AND type IN ('table', 'view', 'virtual')";
            (
                format!("{t} ORDER BY 1, 2"),
                format!(
                    "SELECT t.schema, t.name, c.name, c.type, NOT c.\"notnull\" AND c.pk = 0, c.cid + 1, c.pk FROM ({t}) t \
                     JOIN pragma_table_info(t.name, t.schema) c ORDER BY 1, 2, c.cid"
                ),
                format!(
                    "SELECT t.schema, t.name, l.name, l.\"unique\", l.origin = 'pk', i.name FROM ({t}) t \
                     JOIN pragma_index_list(t.name, t.schema) l JOIN pragma_index_info(l.name, t.schema) i \
                     WHERE i.name IS NOT NULL ORDER BY 1, 2, 3, i.seqno"
                ),
                // `REFERENCES t` without columns means its primary key.
                format!(
                    "SELECT t.schema, t.name, f.id, f.\"from\", t.schema, f.\"table\", \
                     COALESCE(f.\"to\", (SELECT p.name FROM pragma_table_info(f.\"table\", t.schema) p WHERE p.pk = f.seq + 1)) \
                     FROM ({t}) t JOIN pragma_foreign_key_list(t.name, t.schema) f ORDER BY 1, 2, 3, f.seq"
                ),
            )
        } else if pg {
            let w = "table_schema NOT IN ('pg_catalog','information_schema') AND table_schema NOT LIKE 'pg\\_%'";
            (
                format!("SELECT table_schema, table_name, table_type FROM information_schema.tables WHERE {w} ORDER BY 1, 2"),
                format!(
                    "SELECT table_schema, table_name, column_name, \
                     CASE data_type WHEN 'USER-DEFINED' THEN udt_name WHEN 'ARRAY' THEN ltrim(udt_name, '_') || '[]' ELSE data_type END, \
                     is_nullable, ordinal_position FROM information_schema.columns WHERE {w} ORDER BY 1, 2, ordinal_position"
                ),
                "SELECT n.nspname, t.relname, i.relname, ix.indisunique, ix.indisprimary, a.attname \
                 FROM pg_index ix JOIN pg_class t ON t.oid = ix.indrelid JOIN pg_class i ON i.oid = ix.indexrelid \
                 JOIN pg_namespace n ON n.oid = t.relnamespace \
                 CROSS JOIN LATERAL unnest(ix.indkey::int2[]) WITH ORDINALITY AS k(attnum, ord) \
                 JOIN pg_attribute a ON a.attrelid = t.oid AND a.attnum = k.attnum \
                 WHERE n.nspname NOT IN ('pg_catalog','information_schema') AND n.nspname NOT LIKE 'pg\\_%' \
                 ORDER BY 1, 2, 3, k.ord"
                    .to_string(),
                // A key to a partitioned table is repeated for each partition: only the key itself.
                "SELECT n.nspname, t.relname, c.conname, a.attname, fn.nspname, ft.relname, fa.attname \
                 FROM pg_constraint c JOIN pg_class t ON t.oid = c.conrelid JOIN pg_namespace n ON n.oid = t.relnamespace \
                 JOIN pg_class ft ON ft.oid = c.confrelid JOIN pg_namespace fn ON fn.oid = ft.relnamespace \
                 CROSS JOIN LATERAL unnest(c.conkey, c.confkey) WITH ORDINALITY AS k(att, ref, ord) \
                 JOIN pg_attribute a ON a.attrelid = t.oid AND a.attnum = k.att \
                 JOIN pg_attribute fa ON fa.attrelid = ft.oid AND fa.attnum = k.ref \
                 WHERE c.contype = 'f' AND n.nspname NOT IN ('pg_catalog','information_schema') AND n.nspname NOT LIKE 'pg\\_%' \
                 AND NOT EXISTS (SELECT 1 FROM pg_inherits h JOIN pg_constraint p ON p.confrelid = h.inhparent \
                 WHERE h.inhrelid = c.confrelid AND p.contype = 'f' AND p.conrelid = c.conrelid AND p.conkey = c.conkey) \
                 ORDER BY 1, 2, 3, k.ord"
                    .to_string(),
            )
        } else {
            let w = format!(
                "(DATABASE() IS NOT NULL AND table_schema = DATABASE()) OR (DATABASE() IS NULL AND table_schema NOT IN ({MY_SYSTEM}))"
            );
            (
                format!("SELECT CAST(table_schema AS CHAR), CAST(table_name AS CHAR), CAST(table_type AS CHAR) FROM information_schema.tables WHERE {w} ORDER BY 1, 2"),
                format!(
                    "SELECT CAST(table_schema AS CHAR), CAST(table_name AS CHAR), CAST(column_name AS CHAR), CAST(column_type AS CHAR), \
                     CAST(is_nullable AS CHAR), CAST(ordinal_position AS CHAR) FROM information_schema.columns WHERE {w} ORDER BY 1, 2, ordinal_position"
                ),
                format!(
                    "SELECT CAST(table_schema AS CHAR), CAST(table_name AS CHAR), CAST(index_name AS CHAR), CAST(non_unique = 0 AS CHAR), \
                     CAST(index_name = 'PRIMARY' AS CHAR), CAST(column_name AS CHAR) FROM information_schema.statistics WHERE {w} \
                     AND column_name IS NOT NULL ORDER BY 1, 2, 3, seq_in_index"
                ),
                format!(
                    "SELECT CAST(table_schema AS CHAR), CAST(table_name AS CHAR), CAST(constraint_name AS CHAR), CAST(column_name AS CHAR), \
                     CAST(referenced_table_schema AS CHAR), CAST(referenced_table_name AS CHAR), CAST(referenced_column_name AS CHAR) \
                     FROM information_schema.key_column_usage WHERE ({w}) AND referenced_table_name IS NOT NULL ORDER BY 1, 2, 3, ordinal_position"
                ),
            )
        };
        let mut out = Schema::default();
        for r in self.catalog(&tables).await? {
            let kind = if text(&r[2]).to_ascii_uppercase().contains("VIEW") { TableKind::View } else { TableKind::Table };
            node(&mut out, &text(&r[0])).tables.push(Table { name: text(&r[1]), kind, columns: vec![], indexes: vec![], foreign_keys: vec![] });
        }
        for r in self.catalog(&columns).await? {
            if let Some(t) = table(&mut out, &text(&r[0]), &text(&r[1])) {
                let ordinal = int(&r[5]);
                // SQLite: `pk` names an `INTEGER PRIMARY KEY` too, which has no index.
                let primary_key = r.get(6).is_some_and(|v| int(v) > 0);
                t.columns.push(ColumnInfo { name: text(&r[2]), data_type: text(&r[3]), nullable: flag(&r[4]), primary_key, ordinal });
            }
        }
        for r in self.catalog(&indexes).await? {
            let Some(t) = table(&mut out, &text(&r[0]), &text(&r[1])) else { continue };
            let (name, col) = (text(&r[2]), text(&r[5]));
            match t.indexes.last_mut().filter(|i| i.name == name) {
                Some(i) => i.columns.push(col),
                None => t.indexes.push(Index { name, columns: vec![col], unique: flag(&r[3]), primary: flag(&r[4]) }),
            }
        }
        let lite = self.dialect() == Dialect::Sqlite;
        let mut last = None;
        for r in self.catalog(&foreign).await? {
            let (schema, name, id) = (text(&r[0]), text(&r[1]), text(&r[2]));
            let (ref_schema, mut ref_table, mut ref_column) = (text(&r[4]), text(&r[5]), text(&r[6]));
            if lite && let Some(t) = out.schemas.iter().filter(|s| s.name == ref_schema).flat_map(|s| &s.tables).find(|t| t.name.eq_ignore_ascii_case(&ref_table)) {
                // SQLite gives them as the key was written; names ignore case there.
                ref_table = t.name.clone();
                ref_column = t.columns.iter().find(|c| c.name.eq_ignore_ascii_case(&ref_column)).map_or(ref_column, |c| c.name.clone());
            }
            let Some(t) = table(&mut out, &schema, &name) else { continue };
            let key = Some((schema, name, id.clone()));
            match t.foreign_keys.last_mut().filter(|_| last == key) {
                Some(f) => {
                    f.columns.push(text(&r[3]));
                    f.ref_columns.push(ref_column);
                }
                None => t.foreign_keys.push(ForeignKey { name: if lite { String::new() } else { id }, columns: vec![text(&r[3])], ref_schema, ref_table, ref_columns: vec![ref_column] }),
            }
            last = key;
        }
        for t in out.schemas.iter_mut().flat_map(|s| &mut s.tables) {
            for c in &mut t.columns {
                c.primary_key |= t.indexes.iter().any(|i| i.primary && i.columns.contains(&c.name));
            }
        }
        Ok(out)
    }

    /// `CREATE TABLE` / `CREATE VIEW` text. MySQL: `SHOW CREATE`; Postgres: assembled from the
    /// catalog (columns, defaults, identity, constraints, secondary indexes; no storage options,
    /// ownership, partitions or comments).
    pub async fn table_ddl(&mut self, schema: &str, table: &str) -> Result<String, DbError> {
        if let crate::Conn::Es(es) = &self.conn {
            // The index's mapping, as a request that recreates it.
            let (status, text) = es.send("GET", &format!("/{table}/_mapping"), "").await?;
            if status >= 400 {
                return Err(crate::es::http_error(status, &text));
            }
            let v: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
            let body = serde_json::json!({ "mappings": v[table]["mappings"] });
            return Ok(format!("PUT /{table}\n{}", serde_json::to_string_pretty(&body).unwrap_or_default()));
        }
        if let crate::Conn::Mongo(m) = &self.conn {
            return m.ddl(table, &self.spec).await;
        }
        let d = self.dialect();
        let qualified = format!("{}.{}", quote_ident(d, schema), quote_ident(d, table));
        if d == Dialect::Sqlite {
            // As written: the table or view, then its indexes and triggers.
            let rows = self
                .catalog(&format!(
                    "SELECT sql FROM {}.sqlite_schema WHERE tbl_name = {} AND sql IS NOT NULL \
                     ORDER BY CASE type WHEN 'table' THEN 0 WHEN 'view' THEN 0 WHEN 'index' THEN 1 ELSE 2 END, name",
                    quote_ident(d, schema),
                    lit(d, table)
                ))
                .await?;
            if rows.is_empty() {
                return Err(DbError { message: format!("no such table: {schema}.{table}"), ..Default::default() });
            }
            return Ok(rows.iter().map(|r| format!("{};", text(&r[0]).trim_end().trim_end_matches(';'))).collect::<Vec<_>>().join("\n"));
        }
        if d == Dialect::MySql {
            let rows = self.catalog(&format!("SHOW CREATE TABLE {qualified}")).await?;
            return rows.first().and_then(|r| r.get(1)).map(text).ok_or_else(|| DbError { message: format!("no such table: {schema}.{table}"), ..Default::default() });
        }
        let rel = format!("(quote_ident({}) || '.' || quote_ident({}))::regclass", lit(d, schema), lit(d, table));
        let missing = || DbError { message: format!("no such table: {schema}.{table}"), ..Default::default() };
        let kind = self.catalog(&format!("SELECT relkind::text FROM pg_class WHERE oid = to_regclass(quote_ident({}) || '.' || quote_ident({}))", lit(d, schema), lit(d, table))).await?;
        let kind = kind.first().map(|r| text(&r[0])).ok_or_else(missing)?;
        if kind == "v" || kind == "m" {
            let def = self.catalog(&format!("SELECT pg_get_viewdef({rel}, true)")).await?;
            let what = if kind == "m" { "MATERIALIZED VIEW" } else { "VIEW" };
            return Ok(format!("CREATE {what} {qualified} AS\n{}", def.first().map(|r| text(&r[0])).unwrap_or_default().trim_end()));
        }
        let cols = self
            .catalog(&format!(
                "SELECT a.attname, format_type(a.atttypid, a.atttypmod), a.attnotnull, pg_get_expr(d.adbin, d.adrelid), a.attidentity::text, a.attgenerated::text \
                 FROM pg_attribute a LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum \
                 WHERE a.attrelid = {rel} AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum"
            ))
            .await?;
        let mut lines: Vec<String> = cols
            .iter()
            .map(|r| {
                let mut l = format!("    {} {}", quote_ident(d, &text(&r[0])), text(&r[1]));
                let default = (!matches!(r[3], Value::Null)).then(|| text(&r[3]));
                match (text(&r[4]).as_str(), text(&r[5]).as_str(), default) {
                    ("a", _, _) => l += " GENERATED ALWAYS AS IDENTITY",
                    ("d", _, _) => l += " GENERATED BY DEFAULT AS IDENTITY",
                    (_, "s", Some(e)) => l += &format!(" GENERATED ALWAYS AS ({e}) STORED"),
                    (_, _, Some(e)) => l += &format!(" DEFAULT {e}"),
                    _ => {}
                }
                if flag(&r[2]) {
                    l += " NOT NULL";
                }
                l
            })
            .collect();
        let cons = self
            .catalog(&format!(
                "SELECT conname, pg_get_constraintdef(oid) FROM pg_constraint WHERE conrelid = {rel} AND contype IN ('p','u','c','f') \
                 ORDER BY CASE contype WHEN 'p' THEN 0 WHEN 'u' THEN 1 WHEN 'f' THEN 2 ELSE 3 END, conname"
            ))
            .await?;
        lines.extend(cons.iter().map(|r| format!("    CONSTRAINT {} {}", quote_ident(d, &text(&r[0])), text(&r[1]))));
        let mut ddl = format!("CREATE TABLE {qualified} (\n{}\n);", lines.join(",\n"));
        let idx = self
            .catalog(&format!(
                "SELECT pg_get_indexdef(indexrelid) FROM pg_index WHERE indrelid = {rel} AND NOT indisprimary \
                 AND NOT EXISTS (SELECT 1 FROM pg_constraint c WHERE c.conindid = indexrelid) ORDER BY 1"
            ))
            .await?;
        for r in idx {
            ddl += &format!("\n{};", text(&r[0]));
        }
        Ok(ddl)
    }

    /// Runs a catalog query without the row cap, returning raw values.
    pub(crate) async fn catalog(&mut self, sql: &str) -> Result<Vec<Vec<Value>>, DbError> {
        let cap = std::mem::replace(&mut self.max_rows, usize::MAX);
        let r = self.run(sql, Kind::Read, &Page::default()).await;
        self.max_rows = cap;
        r.map(|o| o.rows)
    }
}

fn node<'a>(s: &'a mut Schema, name: &str) -> &'a mut SchemaNode {
    // Rows arrive sorted, so the schema is the last node or a new one.
    if s.schemas.last().is_none_or(|n| n.name != name) {
        s.schemas.push(SchemaNode { name: name.to_string(), tables: vec![] });
    }
    s.schemas.last_mut().expect("just pushed")
}

fn table<'a>(s: &'a mut Schema, schema: &str, name: &str) -> Option<&'a mut Table> {
    s.schemas.iter_mut().find(|n| n.name == schema)?.tables.iter_mut().find(|t| t.name == name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_by_bare_or_qualified_name() {
        let t = |n: &str| Table { name: n.into(), kind: TableKind::Table, columns: vec![], indexes: vec![], foreign_keys: vec![] };
        let s = Schema { schemas: vec![SchemaNode { name: "a".into(), tables: vec![t("x")] }, SchemaNode { name: "b".into(), tables: vec![t("x"), t("y")] }] };
        assert_eq!(s.find("x").unwrap().0, "a");
        assert_eq!(s.find("b.x").unwrap().0, "b");
        assert_eq!(s.find("y").unwrap().0, "b");
        assert!(s.find("a.y").is_none());
        assert_eq!(lit(Dialect::MySql, "a'b\\"), "'a''b\\\\'");
    }
}
