//! Completion in `.es` files (Kibana console): methods at a line start, index names and
//! endpoints in the path, and in the JSON body Query DSL keys and the mapping fields of the
//! path's indices (from the cached schema) where a field name goes.

use db_exec::{Schema, Table};
use sql_split::Dialect;

use super::scan::{self, End, Syntax};
use super::{Completion, Item, Kind, directives, finish, words};

const METHODS: &[&str] = &["GET", "POST", "PUT", "DELETE", "HEAD", "PATCH"];
const ROOT_ENDPOINTS: &[&str] = &[
    "_search", "_count", "_mapping", "_settings", "_cat", "_cluster", "_nodes", "_bulk", "_mget", "_msearch", "_sql", "_aliases", "_alias", "_tasks", "_reindex",
    "_field_caps", "_analyze", "_refresh", "_stats",
];
const INDEX_ENDPOINTS: &[&str] = &[
    "_search", "_count", "_doc", "_create", "_update", "_mapping", "_settings", "_alias", "_bulk", "_mget", "_update_by_query", "_delete_by_query", "_refresh",
    "_stats", "_field_caps", "_analyze", "_explain", "_validate", "_open", "_close", "_forcemerge",
];
const CAT: &[&str] = &["indices", "aliases", "health", "nodes", "shards", "count", "allocation", "segments", "templates", "thread_pool", "master", "plugins", "tasks"];
const CLUSTER: &[&str] = &["health", "state", "stats", "settings", "allocation", "pending_tasks"];
const NODES: &[&str] = &["stats", "info", "hot_threads", "usage"];

/// Keys of the search body.
const ROOT_KEYS: &[&str] = &[
    "query", "size", "from", "sort", "_source", "aggs", "aggregations", "track_total_hits", "highlight", "fields", "search_after", "timeout", "min_score",
    "post_filter", "collapse", "script_fields", "runtime_mappings", "knn",
];
/// What a query can be (under `query`, `must`, `filter`…).
const QUERIES: &[&str] = &[
    "match", "match_all", "match_none", "match_phrase", "match_phrase_prefix", "multi_match", "term", "terms", "range", "bool", "exists", "prefix", "wildcard", "regexp",
    "fuzzy", "ids", "query_string", "simple_query_string", "nested", "constant_score", "function_score", "dis_max",
];
const BOOL: &[&str] = &["must", "filter", "should", "must_not", "minimum_should_match", "boost"];
/// What an aggregation can be (under its name inside `aggs`).
const AGGS: &[&str] = &[
    "terms", "avg", "sum", "min", "max", "cardinality", "value_count", "stats", "extended_stats", "percentiles", "date_histogram", "histogram", "range", "date_range",
    "filter", "filters", "top_hits", "nested", "composite", "missing", "significant_terms", "aggs",
];
/// Under these keys an object's keys are field names (`"match": {"title": …}`).
const FIELD_KEYS: &[&str] = &["match", "match_phrase", "match_phrase_prefix", "term", "terms", "range", "prefix", "wildcard", "regexp", "fuzzy", "sort"];
/// Under these keys strings (or array elements) are field names (`"field": "title"`).
const FIELD_VALUES: &[&str] = &["field", "fields", "_source", "includes", "excludes", "docvalue_fields", "stored_fields", "default_field", "sort", "path"];
/// Under these the query goes.
const QUERY_PARENTS: &[&str] = &["query", "must", "filter", "should", "must_not", "post_filter", "positive", "negative", "queries"];

/// A method with the space before its path, so the path's completion follows.
fn methods() -> Vec<Item> {
    METHODS.iter().map(|m| Item { label: m.to_string(), insert: format!("{m} "), detail: String::new(), kind: Kind::Keyword }).collect()
}

fn line_start(text: &str, at: usize) -> usize {
    text[..at].rfind('\n').map_or(0, |p| p + 1)
}

pub fn complete(text: &str, cursor: usize, schema: Option<&Schema>) -> Completion {
    let none = Completion::default();
    if cursor > text.len() || !text.is_char_boundary(cursor) {
        return none;
    }
    let ls = line_start(text, cursor);
    let line = &text[ls..cursor];
    let trimmed = line.trim_start();
    if trimmed.starts_with('#') || trimmed.starts_with("//") {
        return directives(trimmed, cursor);
    }
    // The request the cursor is in starts at its `METHOD /path` line.
    let file = sql_split::split(text, Dialect::Elastic);
    let st = file.statements.iter().rev().find(|s| s.range.start <= cursor);
    let start = st.map_or(0, |s| s.range.start);
    let on_request_line = st.is_some_and(|s| line_start(text, s.range.start) == ls);
    let head = st.map(|s| &text[s.range.start..s.range.start + text[s.range.start..].find('\n').unwrap_or(text.len() - s.range.start)]).unwrap_or("");
    let path = head.split_whitespace().nth(1).unwrap_or("");

    if on_request_line {
        let rest = trimmed;
        return match rest.split_once(char::is_whitespace) {
            None => finish(cursor - rest.len(), rest, methods()),
            Some((_, p)) => path_items(p.trim_start(), cursor, schema),
        };
    }
    // A word alone on a line outside the body's brackets starts a new request.
    // Before the first request there is no body: the text up to the cursor stands in for one.
    let body_from = if st.is_some() { (start + head.len() + 1).min(cursor) } else { 0 };
    let body = &text[body_from..cursor];
    let (mut toks, end) = scan::lex(body, Syntax::Console);
    if end == End::Line(body.len()) {
        return none;
    }
    let Some(word) = scan::word(body, &mut toks, &end) else { return none };
    let w = scan::walk(body, &toks);
    if w.stack.is_empty() && word.quote.is_none() {
        let alone = trimmed.len() == word.text.len() && trimmed.chars().all(|c| c.is_ascii_alphabetic());
        return if alone { finish(cursor - word.text.len(), word.text, methods()) } else { none };
    }
    let Some(f) = w.stack.last() else { return none };
    let closed = word.quote.is_some_and(|q| text[cursor..].starts_with(q));
    let fields = || fields(schema, path);
    // The key the open object or array sits under, and the one above it.
    let key = f.key.as_deref();
    let grand = w.stack.len().checked_sub(2).and_then(|i| w.stack[i].key.as_deref());
    let mut items = if f.open == b'{' && f.key_pos {
        match key {
            None if w.stack.len() == 1 => words(ROOT_KEYS, Kind::Keyword, ""),
            Some(k) if QUERY_PARENTS.contains(&k) => words(QUERIES, Kind::Keyword, "query"),
            Some("bool") => words(BOOL, Kind::Keyword, ""),
            Some(k) if FIELD_KEYS.contains(&k) => fields(),
            // `"aggs": {"<name>": {…}}`: the aggregation's type.
            Some(_) if matches!(grand, Some("aggs" | "aggregations")) => words(AGGS, Kind::Keyword, "aggregation"),
            _ => return none,
        }
    } else if f.open == b'{' && FIELD_VALUES.contains(&f.last_key.as_deref().unwrap_or("")) || f.open == b'[' && FIELD_VALUES.contains(&key.unwrap_or("")) {
        fields()
    } else {
        return none;
    };
    for i in &mut items {
        i.insert = scan::quoted(&i.label, word.quote, closed, false);
    }
    finish(body_from + word.at, word.text, items)
}

/// After `METHOD `: index names and endpoints, segment by segment; nothing in the query string.
fn path_items(p: &str, cursor: usize, schema: Option<&Schema>) -> Completion {
    if p.contains(['?', ' ']) {
        return Completion::default();
    }
    let segs: Vec<&str> = p.trim_start_matches('/').split('/').collect();
    let last = segs.last().copied().unwrap_or("");
    let word = last.rsplit(',').next().unwrap_or("");
    let at = cursor - word.len();
    let indices = || -> Vec<Item> { tables(schema).filter(|t| !t.name.starts_with('.')).map(|t| Item { label: t.name.clone(), insert: t.name.clone(), detail: "index".into(), kind: Kind::Table }).collect() };
    let items = match segs.len() {
        // Nothing typed: the `/` comes first.
        _ if !p.starts_with('/') => return Completion::default(),
        1 if last.contains(',') => indices(),
        1 => {
            let mut items = indices();
            items.extend(words(ROOT_ENDPOINTS, Kind::Function, "endpoint"));
            items
        }
        2 => match segs[0] {
            "_cat" => words(CAT, Kind::Function, ""),
            "_cluster" => words(CLUSTER, Kind::Function, ""),
            "_nodes" => words(NODES, Kind::Function, ""),
            s if !s.starts_with('_') && !s.is_empty() => words(INDEX_ENDPOINTS, Kind::Function, "endpoint"),
            _ => vec![],
        },
        _ => vec![],
    };
    finish(at, word, items)
}

fn tables(schema: Option<&Schema>) -> impl Iterator<Item = &Table> {
    schema.into_iter().flat_map(|s| &s.schemas).flat_map(|n| &n.tables)
}

/// Fields of the indices the path names (`a,b`, `logs-*`), or of all indices when it names none
/// (`/_search`); a field of several indices once.
fn fields(schema: Option<&Schema>, path: &str) -> Vec<Item> {
    let target = path.trim_start_matches('/').split(['/', '?']).next().unwrap_or("");
    let patterns: Vec<&str> = if target.starts_with('_') || target.is_empty() { vec![] } else { target.split(',').collect() };
    let mut out: Vec<Item> = vec![];
    for t in tables(schema).filter(|t| patterns.is_empty() && !t.name.starts_with('.') || patterns.iter().any(|p| glob(p, &t.name))) {
        for c in &t.columns {
            if !out.iter().any(|i| i.label == c.name) {
                out.push(Item { label: c.name.clone(), insert: String::new(), detail: c.data_type.clone(), kind: Kind::Column });
            }
        }
    }
    out
}

/// `*` matches any run of characters; a leading `-` (exclusion) matches nothing.
fn glob(pattern: &str, name: &str) -> bool {
    if pattern.starts_with('-') {
        return false;
    }
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == name;
    }
    let (first, last) = (parts[0], parts[parts.len() - 1]);
    if !name.starts_with(first) || !name[first.len()..].ends_with(last) || name.len() < first.len() + last.len() {
        return false;
    }
    let mut rest = &name[first.len()..name.len() - last.len()];
    for p in &parts[1..parts.len() - 1] {
        match rest.find(p) {
            Some(i) => rest = &rest[i + p.len()..],
            None => return false,
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use db_exec::{ColumnInfo, SchemaNode, TableKind};

    fn schema() -> Schema {
        let col = |name: &str, ty: &str| ColumnInfo { name: name.into(), data_type: ty.into(), nullable: true, primary_key: false, ordinal: 0 };
        let t = |name: &str, cols: Vec<ColumnInfo>| Table { name: name.into(), kind: TableKind::Table, columns: cols, indexes: vec![], foreign_keys: vec![] };
        Schema {
            schemas: vec![SchemaNode {
                name: "indices".into(),
                tables: vec![
                    t("logs-2026", vec![col("message", "text"), col("@timestamp", "date"), col("host.name", "keyword")]),
                    t("logs-2025", vec![col("message", "text"), col("level", "keyword")]),
                    t("products", vec![col("title", "text"), col("price", "double")]),
                ],
            }],
        }
    }

    fn at(text: &str) -> Completion {
        let cursor = text.find('|').expect("cursor");
        complete(&text.replacen('|', "", 1), cursor, Some(&schema()))
    }

    fn labels(c: &Completion) -> Vec<&str> {
        c.items.iter().map(|i| i.label.as_str()).collect()
    }

    #[test]
    fn methods_at_a_line_start() {
        assert_eq!(labels(&at("G|")), ["GET"]);
        assert_eq!(at("G|").items[0].insert, "GET ");
        assert_eq!(at("G|").start, 0);
        assert!(labels(&at("|")).contains(&"DELETE"));
        // After a request with its body: a new request.
        let c = at("GET /a/_search\n{\"size\": 1}\n\nPO|");
        assert_eq!((labels(&c), c.start), (vec!["POST"], 28));
        // Not inside the body.
        assert!(at("GET /a/_search\n{\n  qu|").items.iter().all(|i| i.label != "GET"));
    }

    #[test]
    fn indices_and_endpoints_in_the_path() {
        let c = at("GET /|");
        let l = labels(&c);
        assert!(l.contains(&"products") && l.contains(&"_search") && l.contains(&"_cat"), "{l:?}");
        let c = at("GET /pro|");
        assert_eq!((c.items[0].label.as_str(), c.start), ("products", 5));
        assert_eq!(labels(&at("GET /products,logs-2|")), ["logs-2025", "logs-2026"]);
        assert!(labels(&at("GET /products/_|")).contains(&"_search"));
        assert_eq!(labels(&at("GET /_cat/ind|")), ["indices"]);
        assert!(labels(&at("GET /_cluster/|")).contains(&"health"));
        assert!(at("GET /products/_search?q|").items.is_empty());
        assert!(at("GET |").items.is_empty());
    }

    #[test]
    fn dsl_keys_by_place() {
        let body = |b: &str| at(&format!("GET /products/_search\n{b}"));
        let c = body("{\"q|");
        assert_eq!((c.items[0].label.as_str(), c.items[0].insert.as_str()), ("query", "query\""));
        assert_eq!(body("{|").items.iter().find(|i| i.label == "size").unwrap().insert, "\"size\"");
        assert!(labels(&body("{\"query\": {\"|")).contains(&"bool"));
        assert!(labels(&body("{\"query\": {\"bool\": {\"|")).contains(&"must"));
        assert!(labels(&body("{\"query\": {\"bool\": {\"filter\": [{\"te|")).contains(&"term"));
        assert!(labels(&body("{\"aggs\": {\"by_price\": {\"|")).contains(&"terms"));
        // Closed after the cursor: not closed twice.
        assert_eq!(body("{\"q|\"}").items[0].insert, "query");
    }

    #[test]
    fn fields_of_the_path_indices() {
        let body = |path: &str, b: &str| at(&format!("GET /{path}\n{b}"));
        let c = body("products/_search", "{\"query\": {\"match\": {\"|");
        assert_eq!(labels(&c), ["price", "title"]);
        assert_eq!(c.items[0].detail, "double");
        assert_eq!(labels(&body("products/_search", "{\"query\": {\"range\": {|")), ["price", "title"]);
        assert_eq!(body("products/_search", "{\"query\": {\"range\": {|").items[0].insert, "\"price\"");
        // Wildcards and lists; a field of several indices once.
        assert_eq!(labels(&body("logs-*/_search", "{\"sort\": [{\"|")), ["@timestamp", "host.name", "level", "message"]);
        // No index in the path: every index.
        assert_eq!(labels(&body("_search", "{\"_source\": [\"pri|")), ["price"]);
        // String values that are fields.
        assert_eq!(labels(&body("products/_search", "{\"aggs\": {\"p\": {\"terms\": {\"field\": \"ti|")), ["title"]);
        assert!(body("products/_search", "{\"query\": {\"match\": {\"title\": \"x|").items.is_empty());
        assert!(body("products/_search", "{\"size\": \"|").items.is_empty());
    }

    #[test]
    fn comments_and_directives() {
        assert_eq!(labels(&at("# @con|")), ["confirm", "connection"]);
        assert!(at("GET /a\n{\n# note |").items.is_empty());
        assert!(at("// a comment |").items.is_empty());
        assert!(complete("GET /é", 6, None).items.is_empty());
    }

    #[test]
    fn globs() {
        assert!(glob("logs-*", "logs-2026") && glob("*-2026", "logs-2026") && glob("l*s-*6", "logs-2026") && glob("*", "x"));
        assert!(!glob("logs-*", "products") && !glob("a*a", "a") && !glob("-logs", "logs"));
    }
}
