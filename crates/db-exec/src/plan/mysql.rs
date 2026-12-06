//! MySQL 8 `EXPLAIN FORMAT=TREE` and `EXPLAIN ANALYZE` text: one `->` line per node.

use super::metrics::split_header;
use super::{Node, new_node};
use crate::{Outcome, Value};

/// Nodes of a one-column result whose text starts with `->`. MySQL has no summary lines.
pub(super) fn parse(o: &Outcome) -> Option<(Vec<Node>, Vec<String>)> {
    let mut lines = Vec::with_capacity(o.rows.len());
    for row in &o.rows {
        match row.first()? {
            Value::Text(t) => lines.push(t.as_str()),
            _ => return None,
        }
    }
    from_tree(&lines.join("\n"))
}

fn from_tree(text: &str) -> Option<(Vec<Node>, Vec<String>)> {
    let mut nodes: Vec<Node> = Vec::new();
    // (arrow column, node index).
    let mut stack: Vec<(usize, usize)> = Vec::new();
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let body = line.trim_start();
        if let Some(rest) = body.strip_prefix("->") {
            let col = line.len() - body.len();
            while stack.last().is_some_and(|&(c, _)| c >= col) {
                stack.pop();
            }
            let parent = stack.last().map(|&(_, i)| i);
            if parent.is_none() && !nodes.is_empty() {
                return None; // a second root: not a plan Siesta knows
            }
            let (label, metrics) = split_header(rest);
            nodes.push(new_node(stack.len(), parent, None, label, metrics));
            stack.push((col, nodes.len() - 1));
        } else {
            nodes.last_mut()?.details.push(body.trim_end().to_string());
        }
    }
    (!nodes.is_empty()).then_some((nodes, Vec::new()))
}
