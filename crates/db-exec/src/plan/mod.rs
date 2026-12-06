//! `EXPLAIN` output as a tree of nodes with metrics, parsed from the rows the server returned.
//! No GUI dependency. Postgres text and JSON are parsed here; MySQL's tree format is in `mysql`.

mod metrics;
mod mysql;
mod pg;

use std::collections::HashSet;

use sql_split::Dialect;

use crate::Outcome;
use metrics::Metrics;

/// What a node's weight (and so its share) is measured in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Basis {
    /// Actual time (`ANALYZE`).
    Time,
    /// Estimated cost (plain `EXPLAIN`, or `TIMING OFF`).
    Cost,
    /// Nothing to weigh (`COSTS OFF` without `ANALYZE`).
    None,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    /// Pre-order; every depth-0 node is a root.
    pub nodes: Vec<Node>,
    /// `Planning Time: 0.120 ms`, `Execution Time: …`, `JIT:` with its indented lines, `Settings: …`, triggers.
    pub summary: Vec<String>,
    pub planning_ms: Option<f64>,
    pub execution_ms: Option<f64>,
    pub basis: Basis,
    /// The node with the largest `self_weight`; `None` for `Basis::None` or a single node.
    pub slowest: Option<usize>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Node {
    pub depth: usize,
    pub parent: Option<usize>,
    /// `InitPlan 1 (returns $0)`, `SubPlan 2`, `CTE recent`.
    pub group: Option<String>,
    /// `Index Scan using t_pkey on t`.
    pub label: String,
    /// The name after ` on ` in the label, without the alias (`public.orders`).
    pub relation: Option<String>,
    pub startup_cost: Option<f64>,
    pub total_cost: Option<f64>,
    pub est_rows: Option<f64>,
    pub width: Option<u64>,
    pub actual: Option<Actual>,
    pub never_executed: bool,
    /// `Filter: …`, `Rows Removed by Filter: 2`, `Buffers: …`.
    pub details: Vec<String>,
    /// Own time (ms) or own estimated cost, by `Plan::basis`.
    pub self_weight: f64,
    /// `self_weight` over the sum of all weights, 0..=1.
    pub share: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Actual {
    /// Per-loop (startup, total) in ms; `None` with `TIMING OFF`.
    pub time_ms: Option<(f64, f64)>,
    /// Rows per loop.
    pub rows: f64,
    pub loops: f64,
}

impl Node {
    /// Actual rows over estimated rows, when they differ at least tenfold (either way).
    pub fn misestimate(&self) -> Option<f64> {
        let (est, actual) = (self.est_rows?, self.actual?.rows);
        if est <= 0.0 {
            return None;
        }
        let ratio = actual / est;
        (ratio >= 10.0 || ratio <= 0.1).then_some(ratio)
    }
}

impl Plan {
    pub fn has_children(&self, i: usize) -> bool {
        self.nodes.get(i + 1).is_some_and(|n| n.depth > self.nodes[i].depth)
    }

    /// Indexes of the nodes to show, skipping the subtrees of folded nodes.
    pub fn visible(&self, folded: &HashSet<usize>) -> Vec<usize> {
        let mut out = Vec::new();
        let mut hidden_below: Option<usize> = None;
        for (i, n) in self.nodes.iter().enumerate() {
            if hidden_below.is_some_and(|d| n.depth > d) {
                continue;
            }
            hidden_below = folded.contains(&i).then_some(n.depth);
            out.push(i);
        }
        out
    }
}

fn new_node(depth: usize, parent: Option<usize>, group: Option<String>, label: String, m: Metrics) -> Node {
    Node {
        depth,
        parent,
        group,
        relation: metrics::relation(&label),
        label,
        startup_cost: m.startup_cost,
        total_cost: m.total_cost,
        est_rows: m.est_rows,
        width: m.width,
        actual: m.actual,
        never_executed: m.never_executed,
        details: Vec::new(),
        self_weight: 0.0,
        share: 0.0,
    }
}

/// Fills weights, shares and `slowest`, and reads the times from the summary.
/// Own weight = inclusive − children's inclusive, clamped at 0; inclusive is
/// `actual total ms × loops` (0 if never executed), or the estimated total cost without times.
// ponytail: parallel workers report per-worker times, so their parents' own time can be over-counted.
fn finish(mut nodes: Vec<Node>, summary: Vec<String>) -> Plan {
    let timed = nodes.iter().any(|n| n.actual.is_some_and(|a| a.time_ms.is_some()));
    let basis = if timed {
        Basis::Time
    } else if nodes.iter().any(|n| n.total_cost.is_some()) {
        Basis::Cost
    } else {
        Basis::None
    };
    let inclusive: Vec<f64> = nodes
        .iter()
        .map(|n| match basis {
            Basis::Time if n.never_executed => 0.0,
            Basis::Time => n.actual.and_then(|a| a.time_ms.map(|(_, total)| total * a.loops)).unwrap_or(0.0),
            Basis::Cost => n.total_cost.unwrap_or(0.0),
            Basis::None => 0.0,
        })
        .map(|w| if w.is_finite() { w } else { 0.0 })
        .collect();
    let mut children = vec![0.0; nodes.len()];
    for (i, n) in nodes.iter().enumerate() {
        if let Some(p) = n.parent {
            children[p] += inclusive[i];
        }
    }
    for (i, n) in nodes.iter_mut().enumerate() {
        n.self_weight = if basis == Basis::None { 0.0 } else { (inclusive[i] - children[i]).max(0.0) };
    }
    let sum: f64 = nodes.iter().map(|n| n.self_weight).sum();
    for n in &mut nodes {
        n.share = if sum > 0.0 { n.self_weight / sum } else { 0.0 };
    }
    let slowest = (basis != Basis::None && nodes.len() > 1)
        .then(|| {
            nodes.iter().enumerate().fold(None::<usize>, |best, (i, n)| match best {
                Some(b) if nodes[b].self_weight >= n.self_weight => Some(b),
                _ => Some(i),
            })
        })
        .flatten()
        .filter(|&i| nodes[i].self_weight > 0.0);
    let ms = |prefix: &str| summary.iter().find_map(|l| l.strip_prefix(prefix)?.trim().strip_suffix("ms")?.trim().parse().ok());
    Plan { planning_ms: ms("Planning Time:"), execution_ms: ms("Execution Time:"), nodes, summary, basis, slowest }
}

/// The plan of an `EXPLAIN` statement's result, `None` when the result is not an `EXPLAIN` Siesta
/// reads (other statement, cut at `max_rows`, other column layout, YAML / XML, MariaDB table).
pub fn parse(text: &str, dialect: Dialect, o: &Outcome) -> Option<Plan> {
    if !sql_split::is_explain(text, dialect) || o.truncated || o.columns.len() != 1 || o.rows.is_empty() {
        return None;
    }
    let (nodes, summary) = match dialect {
        Dialect::Postgres => pg::parse(o)?,
        Dialect::MySql => mysql::parse(o)?,
        _ => return None,
    };
    Some(finish(nodes, summary))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Column, Value};
    use std::time::Duration;

    fn outcome(col: &str, rows: &[&str]) -> Outcome {
        Outcome {
            columns: vec![Column { name: col.into(), type_name: "text".into() }],
            rows: rows.iter().map(|r| vec![Value::Text((*r).into())]).collect(),
            wrapped: false,
            has_more: false,
            truncated: false,
            rows_affected: None,
            notices: vec![],
            executed_sql: String::new(),
            params: vec![],
            in_transaction: false,
            duration: Duration::ZERO,
            raw: None,
        }
    }

    fn pg(sql: &str, text: &str) -> Option<Plan> {
        let lines: Vec<&str> = text.lines().collect();
        parse(sql, Dialect::Postgres, &outcome("QUERY PLAN", &lines))
    }

    const HASH_JOIN: &str = "\
Hash Join  (cost=1.09..2.21 rows=10 width=8) (actual time=0.045..0.052 rows=10 loops=1)
  Hash Cond: (o.customer_id = c.id)
  Buffers: shared hit=3
  ->  Seq Scan on orders o  (cost=0.00..1.10 rows=10 width=8) (actual time=0.010..0.012 rows=10 loops=1)
        Buffers: shared hit=1
  ->  Hash  (cost=1.04..1.04 rows=4 width=4) (actual time=0.020..0.021 rows=4 loops=1)
        Buckets: 1024  Batches: 1  Memory Usage: 9kB
        Buffers: shared hit=2
        ->  Seq Scan on customers c  (cost=0.00..1.04 rows=4 width=4) (actual time=0.012..0.014 rows=4 loops=1)
              Buffers: shared hit=2
Planning Time: 0.120 ms
Execution Time: 0.090 ms";

    #[test]
    fn hash_join_analyze() {
        let p = pg("EXPLAIN (ANALYZE, BUFFERS) SELECT 1", HASH_JOIN).unwrap();
        let depths: Vec<usize> = p.nodes.iter().map(|n| n.depth).collect();
        assert_eq!(depths, [0, 1, 1, 2]);
        let parents: Vec<Option<usize>> = p.nodes.iter().map(|n| n.parent).collect();
        assert_eq!(parents, [None, Some(0), Some(0), Some(2)]);
        assert_eq!(p.nodes[0].label, "Hash Join");
        assert_eq!(p.nodes[0].details, ["Hash Cond: (o.customer_id = c.id)", "Buffers: shared hit=3"]);
        assert_eq!(p.nodes[1].details, ["Buffers: shared hit=1"]);
        assert_eq!(p.nodes[2].details.len(), 2);
        assert_eq!(p.nodes[3].details, ["Buffers: shared hit=2"]);
        assert_eq!(p.nodes[1].total_cost, Some(1.10));
        assert_eq!(p.nodes[1].startup_cost, Some(0.0));
        assert_eq!(p.nodes[1].est_rows, Some(10.0));
        assert_eq!(p.nodes[1].width, Some(8));
        assert_eq!(p.nodes[1].actual, Some(Actual { time_ms: Some((0.010, 0.012)), rows: 10.0, loops: 1.0 }));
        assert_eq!(p.planning_ms, Some(0.120));
        assert_eq!(p.execution_ms, Some(0.090));
        assert_eq!(p.summary, ["Planning Time: 0.120 ms", "Execution Time: 0.090 ms"]);
        assert_eq!(p.basis, Basis::Time);
        assert!((p.nodes.iter().map(|n| n.share).sum::<f64>() - 1.0).abs() < 1e-9);
        // Own times: join 0.019, orders 0.012, hash 0.007, customers 0.014.
        assert_eq!(p.slowest, Some(0));
        assert!((p.nodes[0].self_weight - 0.019).abs() < 1e-9);
    }

    #[test]
    fn nested_loop_inner_scan_is_slowest() {
        let p = pg(
            "EXPLAIN ANALYZE SELECT 1",
            "\
Nested Loop  (cost=0.28..300.00 rows=1000 width=8) (actual time=0.030..3.000 rows=1000 loops=1)
  ->  Seq Scan on a  (cost=0.00..15.00 rows=1000 width=4) (actual time=0.010..0.400 rows=1000 loops=1)
  ->  Index Only Scan using b_pkey on b  (cost=0.28..0.29 rows=1 width=4) (actual time=0.002..0.002 rows=1 loops=1000)
        Index Cond: (id = a.id)
        Heap Fetches: 0
Planning Time: 0.200 ms
Execution Time: 3.100 ms",
        )
        .unwrap();
        assert_eq!(p.slowest, Some(2));
        assert!((p.nodes[2].self_weight - 2.0).abs() < 1e-9);
        assert!((p.nodes[0].self_weight - 0.6).abs() < 1e-9);
        assert_eq!(p.nodes[2].relation.as_deref(), Some("b"));
        assert_eq!(p.nodes[2].actual.unwrap().loops, 1000.0);
    }

    #[test]
    fn plain_explain_weighs_by_cost() {
        let p = pg(
            "EXPLAIN SELECT 1",
            "\
Hash Join  (cost=1.09..2.21 rows=10 width=8)
  Hash Cond: (o.customer_id = c.id)
  ->  Seq Scan on orders o  (cost=0.00..1.10 rows=10 width=8)
  ->  Hash  (cost=1.04..1.04 rows=4 width=4)
        ->  Seq Scan on customers c  (cost=0.00..1.04 rows=4 width=4)",
        )
        .unwrap();
        assert_eq!(p.basis, Basis::Cost);
        assert!(p.nodes.iter().all(|n| n.actual.is_none()));
        assert!(p.planning_ms.is_none() && p.execution_ms.is_none());
        // Own cost: join 2.21 - 1.10 - 1.04 = 0.07, orders 1.10, hash 0, customers 1.04.
        assert_eq!(p.slowest, Some(1));
        assert!((p.nodes.iter().map(|n| n.share).sum::<f64>() - 1.0).abs() < 1e-9);
    }

    #[test]
    fn init_plan_and_sub_plan_groups() {
        let p = pg(
            "EXPLAIN SELECT 1",
            "\
Result  (cost=0.03..0.04 rows=1 width=4)
  InitPlan 1
    ->  Aggregate  (cost=0.02..0.03 rows=1 width=4)
          ->  Seq Scan on t  (cost=0.00..1.10 rows=10 width=4)",
        )
        .unwrap();
        assert_eq!(p.nodes[1].group.as_deref(), Some("InitPlan 1"));
        assert_eq!(p.nodes[1].parent, Some(0));
        assert_eq!(p.nodes[2].group, None);
        assert_eq!((p.nodes[2].parent, p.nodes[2].depth), (Some(1), 2));

        let p = pg(
            "EXPLAIN SELECT 1",
            "\
Seq Scan on t  (cost=0.00..100.00 rows=10 width=4)
  Filter: (a > (SubPlan 1))
  SubPlan 1 (returns $0)
    ->  Index Scan using u_pkey on u  (cost=0.15..8.17 rows=1 width=4)
          Index Cond: (id = t.id)",
        )
        .unwrap();
        assert_eq!(p.nodes[0].details, ["Filter: (a > (SubPlan 1))"]);
        assert_eq!(p.nodes[1].group.as_deref(), Some("SubPlan 1 (returns $0)"));
        assert_eq!(p.nodes[1].parent, Some(0));
        assert_eq!(p.nodes[1].details, ["Index Cond: (id = t.id)"]);
        assert_eq!(p.nodes[1].relation.as_deref(), Some("u"));

        let p = pg(
            "EXPLAIN SELECT 1",
            "\
Nested Loop  (cost=0.00..10.00 rows=1 width=4)
  CTE recent
    ->  Seq Scan on o  (cost=0.00..1.00 rows=1 width=4)
  ->  CTE Scan on recent  (cost=0.00..0.02 rows=1 width=4)",
        )
        .unwrap();
        assert_eq!(p.nodes[1].group.as_deref(), Some("CTE recent"));
        assert_eq!(p.nodes[2].group, None);
        assert_eq!(p.nodes[2].parent, Some(0));
    }

    #[test]
    fn never_executed_node() {
        let p = pg(
            "EXPLAIN ANALYZE SELECT 1",
            "\
Nested Loop  (cost=0.15..10.00 rows=1 width=4) (actual time=0.010..0.010 rows=0 loops=1)
  ->  Seq Scan on a  (cost=0.00..1.00 rows=1 width=4) (actual time=0.008..0.008 rows=0 loops=1)
  ->  Index Scan using b_pkey on b  (cost=0.15..8.17 rows=1 width=4) (never executed)
        Index Cond: (id = a.id)",
        )
        .unwrap();
        let b = &p.nodes[2];
        assert!(b.never_executed);
        assert!(b.actual.is_none());
        assert_eq!(b.total_cost, Some(8.17));
        assert_eq!(b.self_weight, 0.0);
        assert_eq!(b.details, ["Index Cond: (id = a.id)"]);
        assert!(!p.nodes[1].never_executed);
    }

    #[test]
    fn pg18_fractional_rows_and_index_searches() {
        let p = pg(
            "EXPLAIN (ANALYZE) SELECT 1",
            "\
Index Scan using t_pkey on t  (cost=0.28..8.29 rows=1 width=4) (actual time=0.015..0.016 rows=1.00 loops=1)
  Index Cond: (id = 5)
  Index Searches: 1
Planning Time: 0.100 ms
Execution Time: 0.040 ms",
        )
        .unwrap();
        assert_eq!(p.nodes[0].actual.unwrap().rows, 1.0);
        assert_eq!(p.nodes[0].details, ["Index Cond: (id = 5)", "Index Searches: 1"]);
        assert_eq!(p.nodes[0].relation.as_deref(), Some("t"));
        assert_eq!(p.slowest, None);
    }

    #[test]
    fn timing_off_uses_cost() {
        let p = pg(
            "EXPLAIN (ANALYZE, TIMING OFF) SELECT 1",
            "\
Hash Join  (cost=1.09..2.21 rows=10 width=8) (actual rows=10 loops=1)
  Hash Cond: (o.customer_id = c.id)
  ->  Seq Scan on orders o  (cost=0.00..1.10 rows=10 width=8) (actual rows=10 loops=1)
  ->  Hash  (cost=1.04..1.04 rows=4 width=4) (actual rows=4 loops=1)
        ->  Seq Scan on customers c  (cost=0.00..1.04 rows=4 width=4) (actual rows=4 loops=1)
Planning Time: 0.100 ms
Execution Time: 0.050 ms",
        )
        .unwrap();
        assert_eq!(p.basis, Basis::Cost);
        assert_eq!(p.nodes[1].actual, Some(Actual { time_ms: None, rows: 10.0, loops: 1.0 }));
        assert_eq!(p.execution_ms, Some(0.050));
    }

    #[test]
    fn costs_off_without_analyze_has_no_weights() {
        let p = pg(
            "EXPLAIN (COSTS OFF) SELECT 1",
            "\
Hash Join
  Hash Cond: (o.customer_id = c.id)
  ->  Seq Scan on public.orders o
  ->  Hash
        ->  Seq Scan on customers c",
        )
        .unwrap();
        assert_eq!(p.basis, Basis::None);
        assert_eq!(p.slowest, None);
        assert!(p.nodes.iter().all(|n| n.self_weight == 0.0 && n.share == 0.0 && n.total_cost.is_none()));
        assert_eq!(p.nodes.len(), 4);
        assert_eq!(p.nodes[1].relation.as_deref(), Some("public.orders"));
    }

    #[test]
    fn relations() {
        let p = pg(
            "EXPLAIN SELECT 1",
            "\
Nested Loop  (cost=0.00..10.00 rows=1 width=4)
  ->  Seq Scan on public.orders o  (cost=0.00..1.00 rows=1 width=4)
  ->  Index Scan using t_pkey on t  (cost=0.15..8.17 rows=1 width=4)
  ->  Hash Join  (cost=0.15..8.17 rows=1 width=4)",
        )
        .unwrap();
        assert_eq!(p.nodes[1].relation.as_deref(), Some("public.orders"));
        assert_eq!(p.nodes[2].relation.as_deref(), Some("t"));
        assert_eq!(p.nodes[2].label, "Index Scan using t_pkey on t");
        assert_eq!(p.nodes[3].relation, None);
        assert_eq!(p.nodes[0].relation, None);
        for (label, want) in [
            ("Index Scan using idx on t x", Some("t")),
            ("Index Scan using \"idx on x\" on \"my table\" x", Some("\"my table\"")),
            ("Seq Scan on public.\"a b\" t_1", Some("public.\"a b\"")),
            ("Function Scan on generate_series g", Some("generate_series")),
            ("Hash Join", None),
        ] {
            assert_eq!(metrics::relation(label).as_deref(), want, "{label}");
        }
    }

    #[test]
    fn non_finite_numbers_are_ignored() {
        let p = pg(
            "EXPLAIN ANALYZE SELECT 1",
            "\
Nested Loop  (cost=0.00..inf rows=1 width=4) (actual time=0.1..1e308 rows=1 loops=1e308)
  ->  Seq Scan on a  (cost=0.00..1.00 rows=NaN width=4) (actual time=0.1..0.2 rows=1 loops=1)",
        )
        .unwrap();
        assert!(p.nodes.iter().all(|n| n.self_weight.is_finite() && n.share.is_finite()));
        assert_eq!(p.nodes[0].total_cost, None);
    }

    #[test]
    fn quoted_cte_group_and_indented_root_detail() {
        let p = pg(
            "EXPLAIN SELECT 1",
            "\
Nested Loop  (cost=0.00..10.00 rows=1 width=4)
  Filter: (a > 1)
  CTE \"my cte\"
    ->  Seq Scan on o  (cost=0.00..1.00 rows=1 width=4)
Settings: work_mem = '1MB'",
        )
        .unwrap();
        assert_eq!(p.nodes[0].details, ["Filter: (a > 1)"]);
        assert_eq!(p.nodes[1].group.as_deref(), Some("CTE \"my cte\""));
        assert_eq!(p.summary, ["Settings: work_mem = '1MB'"]);
    }

    #[test]
    fn misestimate_thresholds() {
        let p = pg(
            "EXPLAIN ANALYZE SELECT 1",
            "\
Nested Loop  (cost=0.00..10.00 rows=1 width=4) (actual time=0.1..1.0 rows=1 loops=1)
  ->  Seq Scan on a  (cost=0.00..1.00 rows=1 width=4) (actual time=0.1..0.2 rows=500 loops=1)
  ->  Seq Scan on b  (cost=0.00..1.00 rows=100 width=4) (actual time=0.1..0.2 rows=3 loops=1)
  ->  Seq Scan on c  (cost=0.00..1.00 rows=10 width=4) (actual time=0.1..0.2 rows=20 loops=1)
  ->  Seq Scan on d  (cost=0.00..1.00 rows=10 width=4) (never executed)",
        )
        .unwrap();
        assert_eq!(p.nodes[0].misestimate(), None);
        assert_eq!(p.nodes[1].misestimate(), Some(500.0));
        assert_eq!(p.nodes[2].misestimate(), Some(0.03));
        assert_eq!(p.nodes[3].misestimate(), None);
        assert_eq!(p.nodes[4].misestimate(), None);
    }

    #[test]
    fn visible_skips_folded_subtrees() {
        let p = pg("EXPLAIN (ANALYZE, BUFFERS) SELECT 1", HASH_JOIN).unwrap();
        let none = HashSet::new();
        assert_eq!(p.visible(&none), [0, 1, 2, 3]);
        assert_eq!(p.visible(&HashSet::from([2])), [0, 1, 2]);
        assert_eq!(p.visible(&HashSet::from([0])), [0]);
        assert_eq!(p.visible(&HashSet::from([0, 2])), [0]);
        assert_eq!(p.visible(&HashSet::from([1])), [0, 1, 2, 3]);
        assert!(p.has_children(0) && !p.has_children(1) && p.has_children(2) && !p.has_children(3));
    }

    #[test]
    fn number_formats() {
        let (label, m) = metrics::split_header("Seq Scan on t  (cost=0.00..1.23 rows=1e+6 width=4)");
        assert_eq!(label, "Seq Scan on t");
        assert_eq!(m.est_rows, Some(1e6));
        let (label, m) = metrics::split_header("Table scan on t1  (cost=0.35 rows=1) (actual time=0.1..0.2 rows=1 loops=2)");
        assert_eq!(label, "Table scan on t1");
        assert_eq!((m.startup_cost, m.total_cost), (None, Some(0.35)));
        assert_eq!(m.actual.unwrap().loops, 2.0);
        let (label, m) = metrics::split_header("Index lookup on t2 using idx_a (a=t1.a)  (cost=0.1 rows=1)");
        assert_eq!(label, "Index lookup on t2 using idx_a (a=t1.a)");
        assert_eq!(m.total_cost, Some(0.1));
        assert_eq!(metrics::relation(&label).as_deref(), Some("t2"));
    }

    fn pg_json(text: &str) -> Option<Plan> {
        let o = Outcome {
            columns: vec![Column { name: "QUERY PLAN".into(), type_name: "json".into() }],
            rows: vec![vec![Value::Json(serde_json::from_str(text).unwrap())]],
            ..outcome("QUERY PLAN", &[])
        };
        parse("EXPLAIN (ANALYZE, FORMAT JSON) SELECT 1", Dialect::Postgres, &o)
    }

    const HASH_JOIN_JSON: &str = r#"[{"Plan": {"Node Type": "Hash Join", "Parallel Aware": false, "Async Capable": false, "Join Type": "Inner",
      "Startup Cost": 1.09, "Total Cost": 2.21, "Plan Rows": 10, "Plan Width": 8,
      "Actual Startup Time": 0.045, "Actual Total Time": 0.052, "Actual Rows": 10, "Actual Loops": 1,
      "Inner Unique": true, "Hash Cond": "(o.customer_id = c.id)", "Shared Hit Blocks": 3,
      "Plans": [
        {"Node Type": "Seq Scan", "Parent Relationship": "Outer", "Parallel Aware": false, "Async Capable": false,
         "Relation Name": "orders", "Alias": "o", "Startup Cost": 0.00, "Total Cost": 1.10, "Plan Rows": 10, "Plan Width": 8,
         "Actual Startup Time": 0.010, "Actual Total Time": 0.012, "Actual Rows": 10, "Actual Loops": 1, "Shared Hit Blocks": 1},
        {"Node Type": "Hash", "Parent Relationship": "Inner", "Parallel Aware": false, "Async Capable": false,
         "Startup Cost": 1.04, "Total Cost": 1.04, "Plan Rows": 4, "Plan Width": 4,
         "Actual Startup Time": 0.020, "Actual Total Time": 0.021, "Actual Rows": 4, "Actual Loops": 1,
         "Hash Buckets": 1024, "Hash Batches": 1, "Peak Memory Usage": 9,
         "Plans": [
           {"Node Type": "Seq Scan", "Parent Relationship": "Outer", "Parallel Aware": false, "Async Capable": false,
            "Relation Name": "customers", "Alias": "c", "Startup Cost": 0.00, "Total Cost": 1.04, "Plan Rows": 4, "Plan Width": 4,
            "Actual Startup Time": 0.012, "Actual Total Time": 0.014, "Actual Rows": 4, "Actual Loops": 1}]}]},
      "Planning Time": 0.120, "Triggers": [], "Execution Time": 0.090}]"#;

    #[test]
    fn json_matches_text() {
        let t = pg("EXPLAIN (ANALYZE, BUFFERS) SELECT 1", HASH_JOIN).unwrap();
        let j = pg_json(HASH_JOIN_JSON).unwrap();
        assert_eq!(t.nodes.len(), j.nodes.len());
        for (a, b) in t.nodes.iter().zip(&j.nodes) {
            assert_eq!(a.label, b.label);
            assert_eq!((a.depth, a.parent), (b.depth, b.parent));
            assert_eq!((a.startup_cost, a.total_cost, a.est_rows, a.width), (b.startup_cost, b.total_cost, b.est_rows, b.width));
            assert_eq!(a.actual, b.actual);
            assert_eq!(a.relation, b.relation);
            assert!((a.self_weight - b.self_weight).abs() < 1e-9);
        }
        assert_eq!(t.slowest, j.slowest);
        assert_eq!(t.basis, j.basis);
        assert_eq!(t.summary, j.summary);
        assert_eq!((j.planning_ms, j.execution_ms), (Some(0.120), Some(0.090)));
        // Consumed keys are not details.
        assert_eq!(j.nodes[0].details, ["Hash Cond: (o.customer_id = c.id)", "Shared Hit Blocks: 3"]);
        assert!(j.nodes[1].details.iter().all(|d| !d.starts_with("Parent Relationship")));
    }

    #[test]
    fn json_labels() {
        let p = pg_json(
            r#"[{"Plan": {"Node Type": "Aggregate", "Strategy": "Hashed", "Partial Mode": "Simple", "Parallel Aware": false,
              "Startup Cost": 1.0, "Total Cost": 2.0, "Plan Rows": 1, "Plan Width": 4, "Group Key": ["a", "b"],
              "Plans": [
                {"Node Type": "Nested Loop", "Join Type": "Left", "Parent Relationship": "Outer", "Parallel Aware": false,
                 "Startup Cost": 0.0, "Total Cost": 1.5, "Plan Rows": 5, "Plan Width": 4,
                 "Plans": [
                   {"Node Type": "Index Scan", "Parent Relationship": "Outer", "Parallel Aware": false, "Scan Direction": "Backward",
                    "Index Name": "t_pkey", "Relation Name": "t", "Schema": "public", "Alias": "t", "Startup Cost": 0.1, "Total Cost": 0.5, "Plan Rows": 1, "Plan Width": 4},
                   {"Node Type": "Seq Scan", "Parent Relationship": "InitPlan", "Subplan Name": "InitPlan 1 (returns $0)", "Parallel Aware": true,
                    "Relation Name": "orders", "Alias": "o", "Startup Cost": 0.0, "Total Cost": 1.0, "Plan Rows": 5, "Plan Width": 4,
                    "Actual Startup Time": 0.0, "Actual Total Time": 0.0, "Actual Rows": 0, "Actual Loops": 0}]}]}}]"#,
        )
        .unwrap();
        let labels: Vec<&str> = p.nodes.iter().map(|n| n.label.as_str()).collect();
        assert_eq!(labels, ["HashAggregate", "Nested Loop Left Join", "Index Scan Backward using t_pkey on public.t", "Parallel Seq Scan on orders o"]);
        assert_eq!(p.nodes[0].details, ["Group Key: a, b"]);
        assert_eq!(p.nodes[2].relation.as_deref(), Some("public.t"));
        assert_eq!(p.nodes[3].group.as_deref(), Some("InitPlan 1 (returns $0)"));
        assert!(p.nodes[3].never_executed && p.nodes[3].actual.is_none());
        assert_eq!(p.basis, Basis::Cost);
    }

    #[test]
    fn json_rejects_other_shapes() {
        for text in ["[{}]", r#"{"Plan": {"Node Type": "Result"}}"#, "[]"] {
            assert!(pg_json(text).is_none(), "{text}");
        }
        // JSON text in text rows parses too.
        let rows = ["[", "  {", "    \"Plan\": {\"Node Type\": \"Result\", \"Total Cost\": 0.01}", "  }", "]"];
        let p = parse("EXPLAIN (FORMAT JSON) SELECT 1", Dialect::Postgres, &outcome("QUERY PLAN", &rows)).unwrap();
        assert_eq!(p.nodes[0].label, "Result");
    }

    #[test]
    fn json_several_plans_and_triggers() {
        let p = pg_json(
            r#"[{"Plan": {"Node Type": "Result", "Total Cost": 0.01}, "Planning Time": 0.1},
               {"Plan": {"Node Type": "ModifyTable", "Operation": "Delete", "Relation Name": "t", "Alias": "t", "Total Cost": 1.0},
                "Triggers": [{"Trigger Name": "RI_ConstraintTrigger_c_1", "Constraint Name": "fk", "Relation": "u", "Time": 0.5, "Calls": 3},
                             {"Trigger Name": "trg", "Relation": "t", "Time": 1.25, "Calls": 1}], "Execution Time": 2.0}]"#,
        )
        .unwrap();
        let labels: Vec<&str> = p.nodes.iter().map(|n| n.label.as_str()).collect();
        assert_eq!(labels, ["Result", "Delete on t"]);
        assert_eq!(p.nodes[1].depth, 0);
        assert_eq!(
            p.summary,
            ["Planning Time: 0.100 ms", "Trigger for constraint fk on u: time=0.500 calls=3", "Trigger trg on t: time=1.250 calls=1", "Execution Time: 2.000 ms"]
        );
    }

    #[test]
    fn odd_input_does_not_panic() {
        let p = pg("EXPLAIN SELECT 1", "Seq Scan on \"таблица\" ü  (cost=0.00..1e999 rows=99999999999999999999999 width=99999999999999999999)").unwrap();
        assert_eq!(p.nodes[0].label, "Seq Scan on \"таблица\" ü");
        assert_eq!(p.nodes[0].total_cost, None);
        let p = mysql("EXPLAIN ANALYZE SELECT 1", "-> Table scan on `таблица`  (cost=1 rows=2) (actual time=1..2 rows=3 loops=1e999)").unwrap();
        assert_eq!(p.nodes[0].actual.unwrap().loops, 1.0);
        for text in ["", "->", "-> ", "  ->", "\u{a0}-> x", "-> (cost=", "-> a (actual ", "-> a (cost=1 (actual time=.. rows= loops="] {
            let _ = mysql("EXPLAIN ANALYZE SELECT 1", text);
            let _ = pg("EXPLAIN SELECT 1", text);
        }
    }

    fn mysql(sql: &str, text: &str) -> Option<Plan> {
        parse(sql, Dialect::MySql, &outcome("EXPLAIN", &[text]))
    }

    const MYSQL_ANALYZE: &str = "\
-> Nested loop inner join  (cost=4.70 rows=6) (actual time=0.064..0.087 rows=6 loops=1)
    -> Filter: (t1.a is not null)  (cost=0.65 rows=3) (actual time=0.031..0.037 rows=3 loops=1)
        -> Table scan on t1  (cost=0.65 rows=3) (actual time=0.029..0.034 rows=3 loops=1)
    -> Index lookup on t2 using idx_a (a=t1.a)  (cost=1.08 rows=2) (actual time=0.013..0.015 rows=2 loops=3)
";

    #[test]
    fn mysql_explain_analyze() {
        let p = mysql("EXPLAIN ANALYZE SELECT 1", MYSQL_ANALYZE).unwrap();
        let labels: Vec<&str> = p.nodes.iter().map(|n| n.label.as_str()).collect();
        assert_eq!(labels, ["Nested loop inner join", "Filter: (t1.a is not null)", "Table scan on t1", "Index lookup on t2 using idx_a (a=t1.a)"]);
        let depths: Vec<usize> = p.nodes.iter().map(|n| n.depth).collect();
        assert_eq!(depths, [0, 1, 2, 1]);
        let parents: Vec<Option<usize>> = p.nodes.iter().map(|n| n.parent).collect();
        assert_eq!(parents, [None, Some(0), Some(1), Some(0)]);
        assert_eq!(p.nodes[3].relation.as_deref(), Some("t2"));
        assert_eq!(p.nodes[2].relation.as_deref(), Some("t1"));
        assert_eq!((p.nodes[0].startup_cost, p.nodes[0].total_cost, p.nodes[0].est_rows), (None, Some(4.70), Some(6.0)));
        assert_eq!(p.nodes[3].actual, Some(Actual { time_ms: Some((0.013, 0.015)), rows: 2.0, loops: 3.0 }));
        assert_eq!(p.basis, Basis::Time);
        assert!(p.summary.is_empty() && p.planning_ms.is_none() && p.execution_ms.is_none());
        // Own time: join 0.087 - 0.037 - 0.045 = 0.005, filter 0.003, scan 0.034, lookup 0.045.
        assert_eq!(p.slowest, Some(3));
        assert!((p.nodes[3].self_weight - 0.045).abs() < 1e-9);
        assert!((p.nodes.iter().map(|n| n.share).sum::<f64>() - 1.0).abs() < 1e-9);
    }

    #[test]
    fn mysql_tree_without_analyze_weighs_by_cost() {
        let p = mysql(
            "EXPLAIN FORMAT=TREE SELECT 1",
            "-> Nested loop inner join  (cost=4.70 rows=6)\n    -> Table scan on t1  (cost=0.65 rows=3)\n    -> Index lookup on t2 using idx_a (a=t1.a)  (cost=1.08 rows=1e+6)",
        )
        .unwrap();
        assert_eq!(p.basis, Basis::Cost);
        assert!(p.nodes.iter().all(|n| n.actual.is_none()));
        assert_eq!(p.nodes[2].est_rows, Some(1e6));
        assert_eq!(p.nodes[2].label, "Index lookup on t2 using idx_a (a=t1.a)");
        assert_eq!(p.slowest, Some(0));
    }

    #[test]
    fn mysql_lines_without_metrics_and_details() {
        let p = mysql(
            "EXPLAIN ANALYZE SELECT 1",
            "\
-> Filter: (t.a > (select #2))  (cost=0.35 rows=1) (actual time=0.5..0.6 rows=1 loops=1)
    -> Table scan on t  (cost=0.35 rows=1) (actual time=0.1..0.2 rows=1 loops=1)
    -> Select #2 (subquery in condition; run only once)
        -> Aggregate: max(u.b)  (cost=0.45 rows=1) (actual time=0.2..0.2 rows=1 loops=1)
Extra line",
        )
        .unwrap();
        assert_eq!(p.nodes[2].label, "Select #2 (subquery in condition; run only once)");
        assert_eq!(p.nodes[2].total_cost, None);
        assert!(p.nodes[2].actual.is_none());
        assert_eq!(p.nodes[3].parent, Some(2));
        assert_eq!(p.nodes[3].details, ["Extra line"]);
        let never = mysql("EXPLAIN ANALYZE SELECT 1", "-> Table scan on t  (cost=0.35 rows=1) (never executed)").unwrap();
        assert!(never.nodes[0].never_executed);
    }

    #[test]
    fn mysql_unreadable_outputs() {
        // MariaDB table output, FORMAT=JSON, a Postgres dialect plan, a JSON cell.
        assert!(mysql("EXPLAIN SELECT 1", "1").is_none());
        assert!(mysql("EXPLAIN FORMAT=JSON SELECT 1", "{\"query_block\": {\"select_id\": 1}}").is_none());
        assert!(mysql("EXPLAIN SELECT 1", "Seq Scan on t  (cost=0.00..1.00 rows=1 width=4)").is_none());
        let mut o = outcome("EXPLAIN", &["-> Table scan on t"]);
        o.rows[0][0] = Value::Json(serde_json::json!({"query_block": 1}));
        assert!(parse("EXPLAIN FORMAT=JSON SELECT 1", Dialect::MySql, &o).is_none());
        // Two columns (MariaDB `EXPLAIN` table).
        let mut o = outcome("id", &["1"]);
        o.columns.push(Column { name: "select_type".into(), type_name: "text".into() });
        assert!(parse("EXPLAIN SELECT 1", Dialect::MySql, &o).is_none());
    }

    #[test]
    fn not_a_readable_plan() {
        let text = HASH_JOIN.lines().collect::<Vec<_>>();
        let ok = || outcome("QUERY PLAN", &text);
        assert!(parse("EXPLAIN SELECT 1", Dialect::Postgres, &ok()).is_some());
        // Not an EXPLAIN statement.
        assert!(parse("SELECT 'x' AS \"QUERY PLAN\"", Dialect::Postgres, &ok()).is_none());
        assert!(parse("ANALYZE t", Dialect::Postgres, &ok()).is_none());
        // Cut at max_rows.
        let mut o = ok();
        o.truncated = true;
        assert!(parse("EXPLAIN SELECT 1", Dialect::Postgres, &o).is_none());
        // Two columns, wrong column, no rows.
        let mut o = ok();
        o.columns.push(Column { name: "b".into(), type_name: "text".into() });
        assert!(parse("EXPLAIN SELECT 1", Dialect::Postgres, &o).is_none());
        assert!(parse("EXPLAIN SELECT 1", Dialect::Postgres, &outcome("x", &text)).is_none());
        let mut o = ok();
        o.rows.clear();
        assert!(parse("EXPLAIN SELECT 1", Dialect::Postgres, &o).is_none());
        // Non-text cell.
        let mut o = ok();
        o.rows[0][0] = Value::Int(1);
        assert!(parse("EXPLAIN SELECT 1", Dialect::Postgres, &o).is_none());
        // YAML, XML, JSON text.
        let yaml = outcome("QUERY PLAN", &["- Plan: ", "    Node Type: \"Result\""]);
        assert!(parse("EXPLAIN (FORMAT YAML) SELECT 1", Dialect::Postgres, &yaml).is_none());
        let xml = outcome("QUERY PLAN", &["<explain xmlns=\"http://www.postgresql.org/2009/explain\">"]);
        assert!(parse("EXPLAIN (FORMAT XML) SELECT 1", Dialect::Postgres, &xml).is_none());
        let json = outcome("QUERY PLAN", &["[", "  {", "    \"Plan\": {}", "  }", "]"]);
        assert!(parse("EXPLAIN (FORMAT JSON) SELECT 1", Dialect::Postgres, &json).is_none());
        // Dialects without a parser.
        assert!(parse("EXPLAIN SELECT 1", Dialect::Elastic, &ok()).is_none());
    }

    // Frozen outputs of Postgres 17 (`testdata/plan`).
    const FX_INDEX: &str = include_str!("../../testdata/plan/index_scan.txt");
    const FX_NESTED: &str = include_str!("../../testdata/plan/nested_loop.txt");
    const FX_NESTED_JSON: &str = include_str!("../../testdata/plan/nested_loop.json");
    const FX_CTE: &str = include_str!("../../testdata/plan/cte.txt");
    const FX_GATHER: &str = include_str!("../../testdata/plan/gather.txt");
    const FX_DELETE: &str = include_str!("../../testdata/plan/delete.txt");
    const FX_NEVER: &str = include_str!("../../testdata/plan/never.txt");

    fn depths(p: &Plan) -> Vec<usize> {
        p.nodes.iter().map(|n| n.depth).collect()
    }

    fn assert_shares_sum_one(p: &Plan) {
        assert!(p.nodes.iter().all(|n| n.share.is_finite() && n.self_weight.is_finite()));
        let sum: f64 = p.nodes.iter().map(|n| n.share).sum();
        assert!((sum - 1.0).abs() < 1e-9, "{sum}");
    }

    #[test]
    fn real_pg_index_scan_cost() {
        let p = pg("EXPLAIN SELECT * FROM t WHERE id = 5", FX_INDEX).unwrap();
        assert_eq!(p.basis, Basis::Cost);
        assert_eq!(depths(&p), [0]);
        assert_eq!(p.nodes[0].label, "Index Scan using siesta_plan_pt_pkey on siesta_plan_pt");
        assert_eq!(p.nodes[0].relation.as_deref(), Some("siesta_plan_pt"));
        assert_eq!(p.nodes[0].details, ["Index Cond: (id = 5)"]);
        assert_eq!(p.slowest, None);
        assert_eq!(p.execution_ms, None);
    }

    #[test]
    fn real_pg_nested_loop_text_and_json_agree() {
        let p = pg("EXPLAIN (ANALYZE, BUFFERS) SELECT 1", FX_NESTED).unwrap();
        assert_eq!(p.basis, Basis::Time);
        assert_eq!(depths(&p), [0, 1, 1, 2]);
        assert_eq!(p.nodes[2].label, "Memoize");
        assert_eq!(p.nodes[2].actual.unwrap().loops, 49.0);
        assert_eq!(p.nodes[3].actual.unwrap().loops, 49.0);
        assert_eq!(p.execution_ms, Some(0.073));
        assert_eq!(p.planning_ms, Some(0.072));
        assert!(p.summary.iter().any(|l| l == "Planning:"));
        assert_shares_sum_one(&p);
        let slowest = p.slowest.expect("a slowest node");
        assert!(p.nodes.iter().all(|n| n.self_weight <= p.nodes[slowest].self_weight));
        let j = pg_json(FX_NESTED_JSON).unwrap();
        let labels = |p: &Plan| p.nodes.iter().map(|n| (n.depth, n.label.clone(), n.est_rows)).collect::<Vec<_>>();
        assert_eq!(labels(&p), labels(&j));
        assert_eq!(j.basis, Basis::Time);
        assert!(j.execution_ms.is_some());
    }

    #[test]
    fn real_pg_cte_and_init_plan_groups() {
        let p = pg("EXPLAIN ANALYZE SELECT 1", FX_CTE).unwrap();
        assert_eq!(depths(&p), [0, 1, 1, 2]);
        assert_eq!(p.nodes[1].group.as_deref(), Some("CTE c"));
        assert_eq!(p.nodes[2].group.as_deref(), Some("InitPlan 2"));
        assert_eq!(p.nodes[3].group.as_deref(), None);
        assert_eq!(p.nodes[0].group, None);
        assert_shares_sum_one(&p);
    }

    #[test]
    fn real_pg_gather_is_finite() {
        let p = pg("EXPLAIN ANALYZE SELECT count(*) FROM t", FX_GATHER).unwrap();
        assert_eq!(depths(&p), [0, 1, 2, 3]);
        assert_eq!(p.nodes[1].label, "Gather");
        assert_eq!(p.basis, Basis::Time);
        assert_shares_sum_one(&p);
        assert!(p.slowest.is_some());
    }

    #[test]
    fn real_pg_delete_root() {
        let p = pg("EXPLAIN ANALYZE DELETE FROM t WHERE id < 10", FX_DELETE).unwrap();
        assert_eq!(depths(&p), [0, 1]);
        assert!(p.nodes[0].label.starts_with("Delete on"));
        assert_eq!(p.basis, Basis::Time);
    }

    #[test]
    fn real_pg_never_executed() {
        let p = pg("EXPLAIN ANALYZE SELECT 1", FX_NEVER).unwrap();
        assert_eq!(depths(&p), [0, 1, 1]);
        assert!(!p.nodes[1].never_executed);
        assert!(p.nodes[2].never_executed);
        assert_eq!(p.nodes[2].self_weight, 0.0);
        assert_eq!(p.nodes[2].share, 0.0);
        assert_shares_sum_one(&p);
    }
}
