//! Postgres `EXPLAIN` text format.

use super::metrics::split_header;
use super::{Node, new_node};
use crate::{Outcome, Value};

/// Nodes and summary lines of a one-column `QUERY PLAN` result in text format.
// ponytail: T3 adds `from_json` here for `FORMAT JSON` (one `Value::Json` cell).
pub(super) fn parse(o: &Outcome) -> Option<(Vec<Node>, Vec<String>)> {
    if o.columns[0].name != "QUERY PLAN" {
        return None;
    }
    let mut lines = Vec::with_capacity(o.rows.len());
    for row in &o.rows {
        match row.first()? {
            Value::Text(t) => lines.push(t.as_str()),
            _ => return None,
        }
    }
    from_text(&lines.join("\n"))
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
    if t.starts_with("- ") || t.starts_with('<') || t.starts_with('[') || t.starts_with('{') {
        return None; // YAML, XML or JSON text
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
