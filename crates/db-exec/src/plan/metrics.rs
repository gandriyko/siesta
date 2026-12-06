//! The `(cost=… rows=… width=…) (actual time=… rows=… loops=…)` tail of a plan line,
//! shared by the Postgres text and MySQL tree formats.

use super::Actual;

#[derive(Debug, Default, PartialEq)]
pub(super) struct Metrics {
    pub startup_cost: Option<f64>,
    pub total_cost: Option<f64>,
    pub est_rows: Option<f64>,
    pub width: Option<u64>,
    pub actual: Option<Actual>,
    pub never_executed: bool,
}

/// The value of `key=` in `s` (up to whitespace or `)`), when `key` starts a field.
fn token<'a>(s: &'a str, key: &str) -> Option<&'a str> {
    let pat = format!("{key}=");
    s.match_indices(&pat).find(|(i, _)| s[..*i].chars().next_back().is_none_or(|c| c == ' ' || c == '(')).map(|(i, _)| {
        let rest = &s[i + pat.len()..];
        &rest[..rest.find(|c: char| c.is_whitespace() || c == ')').unwrap_or(rest.len())]
    })
}

/// A finite number: `inf` / `NaN` parse in Rust but would poison the weights.
fn finite(s: &str) -> Option<f64> {
    s.parse::<f64>().ok().filter(|v| v.is_finite())
}

fn number(s: &str, key: &str) -> Option<f64> {
    finite(token(s, key)?)
}

/// `a..b` or a single `b` (then `a` is `None`).
fn range(s: &str, key: &str) -> Option<(Option<f64>, f64)> {
    let t = token(s, key)?;
    match t.split_once("..") {
        Some((a, b)) => Some((finite(a), finite(b)?)),
        None => Some((None, finite(t)?)),
    }
}

/// Splits a plan line (without its `->` arrow) into the label and its metrics. The label ends at
/// the first ` (cost=`, ` (actual ` or ` (never executed)`; never at the first `(`, because
/// MySQL labels contain `(a=t1.a)`.
pub(super) fn split_header(line: &str) -> (String, Metrics) {
    let line = line.trim();
    let markers = [" (cost=", " (actual ", " (never executed)"];
    let at = markers.iter().filter_map(|m| line.find(m)).min();
    let Some(at) = at else { return (line.to_string(), Metrics::default()) };
    let (label, tail) = line.split_at(at);
    let mut m = Metrics::default();
    let actual_at = tail.find(" (actual ");
    let cost = &tail[..actual_at.or_else(|| tail.find(" (never executed)")).unwrap_or(tail.len())];
    if cost.contains("(cost=") {
        if let Some((a, b)) = range(cost, "cost") {
            m.startup_cost = a;
            m.total_cost = Some(b);
        }
        m.est_rows = number(cost, "rows");
        m.width = token(cost, "width").and_then(|w| w.parse().ok());
    }
    if let Some(a) = actual_at {
        let actual = &tail[a..];
        if let Some(rows) = number(actual, "rows") {
            let time_ms = range(actual, "time").map(|(a, b)| (a.unwrap_or(b), b));
            m.actual = Some(Actual { time_ms, rows, loops: number(actual, "loops").unwrap_or(1.0) });
        }
    }
    m.never_executed = tail.contains(" (never executed)");
    (label.trim_end().to_string(), m)
}

/// The relation of a label: the first name after the first ` on ` outside double quotes
/// (`public.orders` of `Seq Scan on public.orders o`), without its alias.
pub(super) fn relation(label: &str) -> Option<String> {
    let mut quoted = false;
    let mut start = None;
    for (i, c) in label.char_indices() {
        if c == '"' {
            quoted = !quoted;
        } else if !quoted && label[i..].starts_with(" on ") {
            start = Some(i + 4);
            break;
        }
    }
    let rest = label[start?..].trim_start();
    let mut quoted = false;
    let end = rest.char_indices().find(|&(_, c)| {
        if c == '"' {
            quoted = !quoted;
        }
        !quoted && c.is_whitespace()
    });
    let rel = &rest[..end.map_or(rest.len(), |(i, _)| i)];
    (!rel.is_empty()).then(|| rel.to_string())
}
