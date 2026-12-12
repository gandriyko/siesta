//! Completion in `.mongodb.js` files: collections after `db.`, methods after `db.<collection>.`,
//! cursor methods after the call, fields of the collection (sampled into the cached schema) where
//! a key goes, `$` operators, aggregation stages and `"$field"` paths.

use db_exec::{Schema, Table, TableKind};
use sql_split::{Dialect, MONGO_COLLECTION_METHODS, MONGO_DB_METHODS, MONGO_FIND_CHAIN, MONGO_SHOW};

use super::scan::{self, End, Syntax, T};
use super::{Completion, Item, Kind, directives, finish, words};

const QUERY_OPS: &[&str] = &[
    "$eq", "$ne", "$gt", "$gte", "$lt", "$lte", "$in", "$nin", "$and", "$or", "$nor", "$not", "$exists", "$type", "$regex", "$options", "$elemMatch", "$size", "$all",
    "$expr", "$text", "$mod",
];
const UPDATE_OPS: &[&str] = &["$set", "$unset", "$inc", "$mul", "$rename", "$min", "$max", "$currentDate", "$push", "$pull", "$pullAll", "$addToSet", "$pop", "$setOnInsert"];
const STAGES: &[&str] = &[
    "$match", "$group", "$project", "$sort", "$limit", "$skip", "$unwind", "$lookup", "$addFields", "$set", "$unset", "$count", "$facet", "$replaceRoot", "$sample",
    "$bucket", "$sortByCount", "$graphLookup", "$unionWith", "$out", "$merge",
];
/// Accumulators and expressions inside stages.
const EXPR_OPS: &[&str] = &[
    "$sum", "$avg", "$first", "$last", "$push", "$addToSet", "$cond", "$ifNull", "$concat", "$toString", "$toInt", "$dateToString", "$arrayElemAt", "$filter", "$map",
];
const UPDATES: &[&str] = &["updateOne", "updateMany", "findOneAndUpdate"];

/// The statement under the cursor starts here. A mongosh statement ends at `;` or a line break
/// outside brackets, unless the next line starts with `.`.
fn statement_start(text: &str, cursor: usize) -> usize {
    let file = sql_split::split(text, Dialect::Mongo);
    let Some(st) = file.statements.iter().rev().find(|s| s.range.start <= cursor) else { return line_start(text, cursor) };
    if cursor <= st.range.end {
        return st.range.start;
    }
    let gap = &text[st.range.end..cursor];
    if let Some(p) = gap.rfind(';') {
        return st.range.end + p + 1;
    }
    if !gap.contains('\n') {
        return st.range.start;
    }
    let (mut toks, end) = scan::lex(&text[st.range.start..cursor], Syntax::Js);
    let _ = scan::word(&text[st.range.start..cursor], &mut toks, &end);
    let open = !scan::walk(&text[st.range.start..cursor], &toks).stack.is_empty();
    if open || text[line_start(text, cursor)..cursor].trim_start().starts_with('.') { st.range.start } else { line_start(text, cursor) }
}

fn line_start(text: &str, cursor: usize) -> usize {
    text[..cursor].rfind('\n').map_or(0, |p| p + 1)
}

fn method_items(list: &[&str], detail: &str) -> Vec<Item> {
    list.iter().map(|m| Item { label: format!("{m}()"), insert: format!("{m}("), detail: detail.into(), kind: Kind::Function }).collect()
}

/// After `db.`: the name as is, or `getCollection("…")` when it isn't one.
fn collection_item(t: &Table, insert: String) -> Item {
    let (detail, kind) = match t.kind {
        TableKind::Table => ("collection", Kind::Table),
        TableKind::View => ("view", Kind::View),
    };
    Item { label: t.name.clone(), insert, detail: detail.into(), kind }
}

fn tables(schema: Option<&Schema>) -> impl Iterator<Item = &Table> {
    schema.into_iter().flat_map(|s| &s.schemas).flat_map(|n| &n.tables)
}

pub fn complete(text: &str, cursor: usize, schema: Option<&Schema>) -> Completion {
    if cursor > text.len() || !text.is_char_boundary(cursor) {
        return Completion::default();
    }
    let start = statement_start(text, cursor);
    let prefix = &text[start..cursor];
    let (mut toks, end) = scan::lex(prefix, Syntax::Js);
    let Some(word) = scan::word(prefix, &mut toks, &end) else {
        return match end {
            End::Line(at) => directives(&prefix[at..], cursor),
            _ => Completion::default(),
        };
    };
    let closed = word.quote.is_some_and(|q| text[cursor..].starts_with(q));
    let w = scan::walk(prefix, &toks);
    let tok = |t: scan::Tok| &prefix[t.s..t.e];
    let is = |t: Option<&scan::Tok>, s: &str| t.is_some_and(|t| t.t != T::Str && tok(*t) == s);
    // `db . a . b (` before the first call: the collection path and the method.
    let call_at = w.top.iter().position(|t| is(Some(t), "("));
    let head: Vec<&str> = w.top[..call_at.unwrap_or(w.top.len())].iter().filter(|t| t.t == T::Word).map(|t| tok(*t)).collect();
    let collection = match w.calls.first() {
        Some((m, first)) if m == "getCollection" => first.clone(),
        _ if call_at.is_some() && head.len() > 2 => Some(head[1..head.len() - 1].join(".")),
        _ => None,
    };
    let table = collection.as_deref().and_then(|c| tables(schema).find(|t| t.name == c));
    let at = start + word.at;

    let Some(outer) = w.stack.first() else {
        let items = match (head.first().copied(), w.top.last()) {
            (None, None) => {
                let mut items = words(&["db", "show dbs", "show collections", "show users"], Kind::Keyword, "");
                items.extend(tables(schema).map(|t| {
                    let r = reference(&t.name);
                    Item { label: format!("{r}.find()"), insert: format!("{r}.find({{}})"), detail: "snippet".into(), kind: Kind::Snippet }
                }));
                items
            }
            (Some("show"), Some(_)) if w.top.len() == 1 => words(MONGO_SHOW, Kind::Keyword, ""),
            (Some("db"), Some(dot)) if is(Some(dot), ".") => match w.calls.last() {
                // `db.` / `db.a.`: collections (and sub-collections) or methods.
                None => {
                    let path = head[1..].join(".");
                    if path.is_empty() {
                        let mut items: Vec<Item> = tables(schema).map(|t| collection_item(t, if dotted_ident(&t.name) { t.name.clone() } else { format!("getCollection({:?})", t.name) })).collect();
                        items.extend(method_items(MONGO_DB_METHODS, "database method"));
                        items.extend(method_items(&["getCollection"], "database method"));
                        items
                    } else {
                        let mut items = method_items(MONGO_COLLECTION_METHODS, "method");
                        let sub = format!("{path}.");
                        items.extend(tables(schema).filter_map(|t| t.name.strip_prefix(&sub).filter(|r| dotted_ident(r)).map(|r| collection_item(&Table { name: r.into(), ..t.clone() }, r.into()))));
                        items
                    }
                }
                Some((m, _)) if m == "getCollection" && w.calls.len() == 1 => method_items(MONGO_COLLECTION_METHODS, "method"),
                // `….find({…}).`: cursor methods.
                Some(_) => match main_method(&w.calls, &head) {
                    Some("find") => method_items(MONGO_FIND_CHAIN, "cursor method"),
                    Some("aggregate") => method_items(&MONGO_FIND_CHAIN[MONGO_FIND_CHAIN.len() - 2..], "cursor method"),
                    _ => vec![],
                },
            },
            _ => vec![],
        };
        return finish(at, word.text, items);
    };

    let called = outer.key.as_deref().unwrap_or("");
    // The statement's own method: the first call's (or this one when it is the first).
    let main = main_method(&w.calls, &head).unwrap_or(called);
    let in_main = w.calls.iter().all(|(m, _)| m == "getCollection");
    let f = w.stack.last().expect("stack");
    let fields = |prefix: &str| -> Vec<Item> {
        table.map_or(vec![], |t| t.columns.iter().map(|c| Item { label: format!("{prefix}{}", c.name), insert: String::new(), detail: c.data_type.clone(), kind: Kind::Column }).collect())
    };
    let mut items;
    if called == "getCollection" && w.stack.len() == 1 && word.quote.is_some() {
        items = tables(schema).map(|t| collection_item(t, String::new())).collect();
    } else if f.open == b'{' && f.key_pos {
        items = if in_main && main == "aggregate" && w.stack.len() == 3 && w.stack[1].open == b'[' {
            words(STAGES, Kind::Keyword, "stage")
        } else if in_main && UPDATES.contains(&main) && w.stack.len() == 2 && outer.arg == 1 {
            words(UPDATE_OPS, Kind::Keyword, "update operator")
        } else if word.text.starts_with('$') {
            let mut ops = words(QUERY_OPS, Kind::Keyword, "operator");
            if main == "aggregate" {
                ops.extend(words(EXPR_OPS, Kind::Keyword, "expression"));
            }
            ops
        } else {
            fields("")
        };
    } else if word.quote.is_some() && called == "distinct" && w.stack.len() == 1 && outer.arg == 0 {
        items = fields("");
    } else if word.quote.is_some() && main == "aggregate" && word.text.starts_with('$') {
        items = fields("$");
    } else {
        return Completion::default();
    }
    for i in &mut items {
        let bare_ok = scan::js_ident(&i.label);
        i.insert = scan::quoted(&i.label, word.quote, closed, bare_ok);
    }
    finish(at, word.text, items)
}

/// The method of the statement's first call that isn't `getCollection`, or of the head
/// (`db.a.find` before its `(` is closed).
fn main_method<'a>(calls: &'a [(String, Option<String>)], head: &[&'a str]) -> Option<&'a str> {
    calls.iter().map(|(m, _)| m.as_str()).find(|m| *m != "getCollection").or_else(|| head.last().copied().filter(|_| head.len() > 1))
}

/// `db.<name>` works: every dotted part is an identifier.
fn dotted_ident(name: &str) -> bool {
    name.split('.').all(scan::js_ident)
}

/// How a statement names the collection.
fn reference(name: &str) -> String {
    if dotted_ident(name) { format!("db.{name}") } else { format!("db.getCollection({name:?})") }
}

#[cfg(test)]
mod tests {
    use super::*;
    use db_exec::{ColumnInfo, SchemaNode};

    fn schema() -> Schema {
        let col = |name: &str, ty: &str| ColumnInfo { name: name.into(), data_type: ty.into(), nullable: true, primary_key: name == "_id", ordinal: 0 };
        let t = |name: &str, kind, cols: Vec<ColumnInfo>| Table { name: name.into(), kind, columns: cols, indexes: vec![], foreign_keys: vec![] };
        Schema {
            schemas: vec![SchemaNode {
                name: "app".into(),
                tables: vec![
                    t("orders", TableKind::Table, vec![col("_id", "objectId"), col("total", "double"), col("user.name", "string")]),
                    t("orders.archive", TableKind::Table, vec![]),
                    t("audit-log", TableKind::Table, vec![col("at", "date")]),
                    t("big_orders", TableKind::View, vec![]),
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

    fn insert<'a>(c: &'a Completion, label: &str) -> &'a str {
        &c.items.iter().find(|i| i.label == label).unwrap_or_else(|| panic!("{label}: {:?}", labels(c))).insert
    }

    #[test]
    fn collections_and_methods_after_db() {
        let c = at("db.|");
        let l = labels(&c);
        assert!(l.contains(&"orders") && l.contains(&"big_orders") && l.contains(&"runCommand()") && l.contains(&"getCollection()"), "{l:?}");
        assert_eq!(insert(&c, "audit-log"), "getCollection(\"audit-log\")");
        assert_eq!(insert(&c, "orders.archive"), "orders.archive");
        assert_eq!(c.items.iter().find(|i| i.label == "big_orders").unwrap().kind, Kind::View);
        let c = at("db.ord|");
        assert_eq!((c.items[0].label.as_str(), c.start), ("orders", 3));
        // `db.orders.`: its methods, then its sub-collections.
        let c = at("db.orders.f|");
        assert_eq!((c.items[0].label.as_str(), insert(&c, "find()")), ("find()", "find("));
        assert!(labels(&at("db.orders.|")).contains(&"archive"));
        assert!(labels(&at("db.getCollection(\"audit-log\").|")).contains(&"insertOne()"));
    }

    #[test]
    fn cursor_methods_after_the_call() {
        let l = labels(&at("db.orders.find({ total: 1 }).|")).into_iter().map(String::from).collect::<Vec<_>>();
        assert!(l.contains(&"sort()".into()) && l.contains(&"limit()".into()));
        assert_eq!(labels(&at("db.orders.aggregate([]).|")), ["explain()", "toArray()"]);
        assert!(labels(&at("db.orders.find().sort({}).|")).contains(&"limit()"));
        assert!(at("db.orders.insertOne({}).|").items.is_empty());
        // A chain on the next line belongs to the statement.
        assert!(labels(&at("db.orders.find({})\n  .|")).contains(&"skip()"));
    }

    #[test]
    fn statement_start_snippets_and_show() {
        let c = at("|");
        let l = labels(&c);
        assert!(l.contains(&"db") && l.contains(&"show collections") && l.contains(&"db.orders.find()"), "{l:?}");
        assert_eq!(insert(&c, "db.getCollection(\"audit-log\").find()"), "db.getCollection(\"audit-log\").find({})");
        assert_eq!(labels(&at("show c|")), ["collections"]);
        // A new line after a finished call is a new statement.
        assert!(labels(&at("db.orders.find({})\nsh|")).contains(&"show dbs"));
        assert!(labels(&at("db.orders.find({}); d|")).contains(&"db"));
    }

    #[test]
    fn fields_where_a_key_goes() {
        let c = at("db.orders.find({ |");
        assert_eq!(labels(&c), ["_id", "total", "user.name"]);
        assert_eq!(insert(&c, "user.name"), "\"user.name\"");
        assert_eq!(insert(&c, "total"), "total");
        assert_eq!(c.items[0].detail, "objectId");
        assert_eq!(labels(&at("db.orders.find({ total: 1, us|")), ["user.name"]);
        // Nested and in other arguments and chains.
        assert!(labels(&at("db.orders.find({ $or: [{ to|")).contains(&"total"));
        assert!(labels(&at("db.orders.find({}, { |")).contains(&"total"));
        assert!(labels(&at("db.orders.find({}).sort({ |")).contains(&"total"));
        assert!(labels(&at("db.orders.createIndex({ |")).contains(&"total"));
        assert!(labels(&at("db.getCollection(\"audit-log\").find({ |")).contains(&"at"));
        // In an open string: the name and the closing quote, unless it is already there.
        let c = at("db.orders.find({ \"user.|");
        assert_eq!((labels(&c), insert(&c, "user.name"), c.start), (vec!["user.name"], "user.name\"", 18));
        assert_eq!(insert(&at("db.orders.find({ 'tot|' })"), "total"), "total");
        // Not where a value goes, nor for an unknown collection.
        assert!(at("db.orders.find({ total: |").items.is_empty());
        assert!(at("db.nope.find({ |").items.is_empty());
        assert!(at("db.orders.find({ total: 'x|").items.is_empty());
    }

    #[test]
    fn operators_stages_and_paths() {
        let c = at("db.orders.find({ total: { $g|");
        assert_eq!(labels(&c)[..2], ["$gt", "$gte"]);
        assert_eq!(c.items[0].insert, "$gt");
        assert!(labels(&at("db.orders.updateOne({ _id: 1 }, { |")).contains(&"$set"));
        assert!(!labels(&at("db.orders.updateOne({ |")).contains(&"$set"));
        let c = at("db.orders.aggregate([{ $m|");
        assert_eq!(labels(&c)[..2], ["$match", "$merge"]);
        assert!(labels(&at("db.orders.aggregate([{ $match: {} }, { |")).contains(&"$group"));
        // Inside a stage: fields, `$` expressions, `"$field"` paths.
        assert!(labels(&at("db.orders.aggregate([{ $match: { |")).contains(&"total"));
        assert!(labels(&at("db.orders.aggregate([{ $group: { _id: null, n: { $su|")).contains(&"$sum"));
        let c = at("db.orders.aggregate([{ $group: { _id: \"$|");
        assert_eq!((insert(&c, "$total"), c.start), ("$total\"", 39));
        assert_eq!(labels(&at("db.orders.distinct(\"to|")), ["total"]);
        assert!(labels(&at("db.getCollection(\"au|")).contains(&"audit-log"));
    }

    #[test]
    fn nothing_in_comments_regexes_and_after_literals() {
        for s in ["// note |", "db.orders.find({ a: /x|", "/* db.| */", "db.orders.find({ total: 12|", "db.orders.find({ a: 'x' |"] {
            assert!(at(s).items.is_empty(), "{s}");
        }
        assert_eq!(labels(&at("// @con|")), ["confirm", "connection"]);
        assert!(complete("db.é", 4, None).items.is_empty());
        assert!(complete("db.", 100, None).items.is_empty());
        // No schema yet: methods still come.
        assert!(complete("db.orders.", 10, None).items.iter().any(|i| i.label == "find()"));
    }
}
