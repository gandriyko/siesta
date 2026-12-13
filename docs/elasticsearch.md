[← Siesta](../README.md)

# Elasticsearch

An `.es` file holds requests in the Kibana Dev Tools console format, so it pastes into Kibana unchanged.

<img src="elasticsearch.png" width="900" alt="Siesta with an .es file: a search, an aggregation and an update request, the hits of the search in the JSON tab">

```
# @connection es-dev

# @name adults
GET /users/_search
{ "query": { "range": { "age": { "gte": 18 } } } }

POST /_sql?format=json
{ "query": "SELECT name, age FROM users ORDER BY age DESC" }
```

- A `METHOD /path` line starts a request; the lines after it are its JSON body.
- Comments and directives start with `#` (`# @connection`, `# @name`, `# @confirm`).
- Kibana's `"""…"""` strings work.

## Connection

```jsonc
// ~/.config/siesta/connections/es-dev.json
{ "driver": "elasticsearch", "url": "https://es.internal:9200", "user": "elastic" }
```

- HTTPS with certificate and hostname verification is the default, including on localhost. An explicit `ssl.mode` overrides the URL scheme. Both `require` and `prefer` skip certificate verification.
- For local development, set `"url": "http://127.0.0.1:9200"` or set `"ssl": {"mode": "disable"}` with a loopback host. HTTP authentication is limited to direct connections to `localhost`, `127.0.0.0/8` or `::1`.
- Remote and SSH connections require HTTPS for Basic auth and API keys. Explicit HTTP still allows anonymous requests. Redirects are disabled. HTTP and SSH connections bypass system proxies.
- `user` with a password is basic auth. A password without `user` is an API key.
- No database, socket, schema or init SQL.

## Results

| Response | Shown as |
|---|---|
| `_search` | Documents: `_id`, then the `_source` fields |
| `_sql` | Its columns and rows |
| `_cat/*` | A table |
| Anything else | One `response` cell with the whole JSON |

- Results open in the **JSON** tab. **Raw** shows the whole response (`hits.total`, `aggregations`, `_shards`). **Table** shows documents in rows.
- A `_search` without its own `size` / `from` pages on the server. The column sort and filters go into the request.
- For aggregations, set `"size": 0`.
- **Export** and `siesta export` write every hit of a `_search`, also past 10 000, and every row of `_sql`. A `_search` with its own `size` / `from` writes only those hits. A failed shard fails the export.

## Safety

- `_search`, `GET`, `HEAD` and reading `POST`s (`_count`, `_msearch`, `_sql`, …) are reads. Everything else writes.
- `protected` and `read_only` work as for SQL. `read_only` is checked only in Siesta: Elasticsearch has no read-only session.
- Paths are judged as sent: `/_search/../i/_delete_by_query` is a delete.
- Cancel drops the request; Elasticsearch may still finish it.

## Schema

The DB tab lists indices with their mapping fields. A double click inserts `GET /index/_search`; **DDL** shows `PUT /index` with the mapping.

Completion uses the same schema. At a line start it offers methods. In the path it offers index names and endpoints (`_search`, `_cat/indices`…). In the body it offers Query DSL keys by place (`query`, `bool`, `must`, aggregation types). Where a field name goes (`match`, `range`, `sort`, `"field": "…"`, `_source`), it offers the mapping fields of the path's indices; wildcards like `logs-*` count, and `/_search` offers the fields of every index.
