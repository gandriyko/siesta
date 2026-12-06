//! Postgres `EXPLAIN` text format.

use serde_json::{Map, Value as Json};

use super::metrics::{Metrics, split_header};
use super::{Actual, Node, new_node};
use crate::{Outcome, Value};

/// Nodes and summary lines of a one-column `QUERY PLAN` result in text or `FORMAT JSON`.
pub(super) fn parse(o: &Outcome) -> Option<(Vec<Node>, Vec<String>)> {
    if o.columns[0].name != "QUERY PLAN" {
        return None;
    }
    if let [row] = o.rows.as_slice()
        && let Some(Value::Json(v)) = row.first()
    {
        return from_json(v);
    }
    let mut lines = Vec::with_capacity(o.rows.len());
    for row in &o.rows {
        match row.first()? {
            Value::Text(t) => lines.push(t.as_str()),
            _ => return None,
        }
    }
    let text = lines.join("\n");
    if text.trim_start().starts_with(['[', '{']) {
        return from_json(&serde_json::from_str(&text).ok()?);
    }
    from_text(&text)
}

/// Summary section markers: they start at column 0 after the root node.
fn is_summary_start(line: &str) -> bool {
    !line.starts_with(' ') && !line.starts_with("->")
}

/// A line that names the sub-plan the next node belongs to.
fn is_group(trimmed: &str) -> bool {
    let word = |p: &str| trimmed.strip_prefix(p).is_some_and(|r| r.starts_with(|c: char| c.is_ascii_digit()));
    !trimmed.contains("(cost=") && (word("InitPlan ") || word("SubPlan ") || trimmed.strip_prefix("CTE ").is_some_and(|r| !r.is_empty() && (r.starts_with('"') && r.ends_with('"') || !r.contains(char::is_whitespace))))
}

fn from_text(text: &str) -> Option<(Vec<Node>, Vec<String>)> {
    let mut lines = text.lines().filter(|l| !l.trim().is_empty());
    let root = lines.next()?;
    let t = root.trim_start();
    if t.starts_with("- ") || t.starts_with('<') {
        return None; // YAML or XML
    }
    let (label, metrics) = split_header(root);
    let mut nodes = vec![new_node(0, None, None, label, metrics)];
    let mut summary = Vec::new();
    // (arrow column, node index); the root sits left of every arrow.
    let mut stack: Vec<(i64, usize)> = vec![(-1, 0)];
    let mut group: Option<String> = None;
    for line in lines {
        if !summary.is_empty() || is_summary_start(line) {
            summary.push(line.trim_end().to_string());
        } else if let Some(arrow) = line.find("->  ").filter(|&at| line[..at].trim().is_empty()) {
            let col = arrow as i64;
            while stack.last().is_some_and(|&(c, _)| c >= col) {
                stack.pop();
            }
            let parent = stack.last().map(|&(_, i)| i);
            let (label, metrics) = split_header(&line[arrow + 4..]);
            nodes.push(new_node(stack.len(), parent, group.take(), label, metrics));
            stack.push((col, nodes.len() - 1));
        } else if is_group(line.trim()) {
            group = Some(line.trim().to_string());
        } else {
            nodes.last_mut()?.details.push(line.trim().to_string());
        }
    }
    Some((nodes, summary))
}

/// Keys read into the label, the metrics or the group; every other key becomes a detail.
const CONSUMED: &[&str] = &[
    "Node Type", "Parent Relationship", "Subplan Name", "Relation Name", "Schema", "Alias", "Index Name", "Join Type", "Strategy", "Partial Mode",
    "Parallel Aware", "Scan Direction", "CTE Name", "Function Name", "Operation", "Command", "Startup Cost", "Total Cost", "Plan Rows",
    "Plan Width", "Actual Startup Time", "Actual Total Time", "Actual Rows", "Actual Loops", "Plans", "Async Capable", "Inner Unique",
];

/// `quote_identifier`: plain lower-case names stay bare.
fn quote(name: &str) -> String {
    let plain = name.starts_with(|c: char| c.is_ascii_lowercase() || c == '_') && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '$');
    if plain { name.to_string() } else { format!("\"{}\"", name.replace('"', "\"\"")) }
}

/// A value as the text format prints it: strings bare, arrays joined with `, `.
fn show(v: &Json) -> String {
    match v {
        Json::String(s) => s.clone(),
        Json::Array(a) => a.iter().map(show).collect::<Vec<_>>().join(", "),
        Json::Null => "null".into(),
        other => other.to_string(),
    }
}

/// The node's name as the text format prints it, up to (not including) the relation.
fn json_label(p: &Map<String, Json>) -> Option<String> {
    let s = |k: &str| p.get(k).and_then(Json::as_str);
    let ty = s("Node Type")?;
    let mut name = match (ty, s("Strategy")) {
        ("Aggregate", Some("Sorted")) => "GroupAggregate".to_string(),
        ("Aggregate", Some("Hashed")) => "HashAggregate".to_string(),
        ("Aggregate", Some("Mixed")) => "MixedAggregate".to_string(),
        ("SetOp", strategy) => {
            let base = if strategy == Some("Hashed") { "HashSetOp" } else { "SetOp" };
            s("Command").map_or_else(|| base.to_string(), |c| format!("{base} {c}"))
        }
        ("ModifyTable", _) => s("Operation").unwrap_or(ty).to_string(),
        _ => ty.to_string(),
    };
    if ty == "Aggregate" && let Some(mode @ ("Partial" | "Finalize")) = s("Partial Mode") {
        name = format!("{mode} {name}");
    }
    if let Some(jt) = s("Join Type").filter(|j| *j != "Inner") {
        if let Some(base) = name.strip_suffix(" Join") {
            name = format!("{base} {jt} Join");
        } else if name.ends_with("Nested Loop") {
            name = format!("{name} {jt} Join");
        }
    }
    if p.get("Parallel Aware").and_then(Json::as_bool) == Some(true) {
        name = format!("Parallel {name}");
    }
    if s("Scan Direction") == Some("Backward") {
        name.push_str(" Backward");
    }
    let mut named = true;
    if ty == "Bitmap Index Scan" {
        if let Some(i) = s("Index Name") {
            name = format!("{name} on {}", quote(i));
        }
        return Some(name);
    }
    if let Some(i) = s("Index Name") {
        name = format!("{name} using {}", quote(i));
    }
    let object = if let Some(r) = s("Relation Name") {
        Some(match s("Schema") {
            Some(sc) => format!("{}.{}", quote(sc), quote(r)),
            None => quote(r),
        })
    } else if let Some(c) = s("CTE Name") {
        Some(quote(c))
    } else if let Some(f) = s("Function Name") {
        Some(match s("Schema") {
            Some(sc) => format!("{}.{}", quote(sc), quote(f)),
            None => quote(f),
        })
    } else {
        named = false;
        None
    };
    match (object, s("Alias")) {
        (Some(o), alias) => {
            let plain = s("Relation Name").or(s("CTE Name")).or(s("Function Name"));
            name = format!("{name} on {o}");
            if let Some(a) = alias.filter(|a| Some(*a) != plain) {
                name = format!("{name} {}", quote(a));
            }
        }
        (None, Some(a)) if !named && matches!(ty, "Subquery Scan" | "Values Scan") => name = format!("{name} on {}", quote(a)),
        _ => {}
    }
    Some(name)
}

fn json_metrics(p: &Map<String, Json>) -> Metrics {
    let f = |k: &str| p.get(k).and_then(Json::as_f64).filter(|v| v.is_finite());
    let mut m = Metrics {
        startup_cost: f("Startup Cost"),
        total_cost: f("Total Cost"),
        est_rows: f("Plan Rows"),
        width: p.get("Plan Width").and_then(Json::as_u64),
        ..Metrics::default()
    };
    let loops = f("Actual Loops");
    if loops == Some(0.0) {
        m.never_executed = true;
    } else if let Some(rows) = f("Actual Rows") {
        let time_ms = f("Actual Total Time").map(|t| (f("Actual Startup Time").unwrap_or(t), t));
        m.actual = Some(Actual { time_ms, rows, loops: loops.unwrap_or(1.0) });
    }
    m
}

fn json_node(p: &Map<String, Json>, depth: usize, parent: Option<usize>, nodes: &mut Vec<Node>) -> Option<()> {
    let group = p.get("Subplan Name").and_then(Json::as_str).map(str::to_string);
    let mut node = new_node(depth, parent, group, json_label(p)?, json_metrics(p));
    node.details = p.iter().filter(|(k, _)| !CONSUMED.contains(&k.as_str())).map(|(k, v)| format!("{k}: {}", show(v))).collect();
    nodes.push(node);
    let me = nodes.len() - 1;
    for child in p.get("Plans").and_then(Json::as_array).into_iter().flatten() {
        json_node(child.as_object()?, depth + 1, Some(me), nodes)?;
    }
    Some(())
}

/// Nodes and summary lines of `EXPLAIN (FORMAT JSON)`: an array of `{ "Plan": … }` objects
/// (several when rules rewrite the statement into more queries; each plan is a root).
fn from_json(v: &Json) -> Option<(Vec<Node>, Vec<String>)> {
    let tops = v.as_array()?;
    let mut nodes = Vec::new();
    let mut summary = Vec::new();
    for top in tops {
        let top = top.as_object()?;
        json_node(top.get("Plan")?.as_object()?, 0, None, &mut nodes)?;
        json_summary(top, &mut summary);
    }
    (!nodes.is_empty()).then_some((nodes, summary))
}

fn json_summary(top: &Map<String, Json>, summary: &mut Vec<String>) {
    let ms = |k: &str| top.get(k).and_then(Json::as_f64).map(|t| format!("{k}: {t:.3} ms"));
    if let Some(Json::Object(s)) = top.get("Settings") {
        summary.push(format!("Settings: {}", s.iter().map(|(k, v)| format!("{k} = '{}'", show(v))).collect::<Vec<_>>().join(", ")));
    }
    if let Some(Json::Object(pl)) = top.get("Planning") {
        summary.push("Planning:".into());
        summary.extend(pl.iter().map(|(k, v)| format!("  {k}: {}", show_object(v))));
    }
    summary.extend(ms("Planning Time"));
    for t in top.get("Triggers").and_then(Json::as_array).into_iter().flatten() {
        let g = |k: &str| t.get(k).map_or(String::new(), show);
        // As the text format: constraint triggers are named by their constraint.
        let mut line = match t.get("Constraint Name") {
            Some(c) => format!("Trigger for constraint {}", show(c)),
            None => format!("Trigger {}", g("Trigger Name")),
        };
        if t.get("Relation").is_some() {
            line.push_str(&format!(" on {}", g("Relation")));
        }
        let time = t.get("Time").and_then(Json::as_f64).map_or_else(|| g("Time"), |t| format!("{t:.3}"));
        summary.push(format!("{line}: time={time} calls={}", g("Calls")));
    }
    if let Some(Json::Object(j)) = top.get("JIT") {
        summary.push("JIT:".into());
        summary.extend(j.iter().map(|(k, v)| format!("  {k}: {}", show_object(v))));
    }
    summary.extend(ms("Execution Time"));
}

/// Like [`show`], with objects as `key=value` pairs.
fn show_object(v: &Json) -> String {
    match v {
        Json::Object(o) => o.iter().map(|(k, v)| format!("{k}={}", show(v))).collect::<Vec<_>>().join(" "),
        other => show(other),
    }
}
