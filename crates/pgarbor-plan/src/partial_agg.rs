//! `enable_partitionwise_aggregate` where a group can have rows in several partitions: each partition is aggregated as
//! far as transition states, the results are appended, and a final step combines the states (PG
//! `PARTITIONWISE_AGGREGATE_PARTIAL`).
use pgarbor_common::{PgError, Result};
use pgarbor_sql::ir::{BoundExpr, ExprKind};

use crate::context::PlannerState;
use crate::cost;
use crate::scan_cost::Cost;
use crate::plan::{AggSplit, AggStrategy, AggregateNode, AppendNode, Estimate, NodeKind, PlanNode, SortKeySpec};

fn empty() -> PlanNode {
    PlanNode::new(NodeKind::Append(AppendNode::default()), Vec::new())
}

/// The Append of partitions below an aggregate, with or without a sort over it.
fn partitions(a: &AggregateNode) -> Option<(&AppendNode, Option<&Vec<SortKeySpec>>)> {
    let (input, sort) = match &a.input.kind {
        NodeKind::Sort(s) if s.limit.is_none() => (&s.input, Some(&s.keys)),
        _ => (&a.input, None),
    };
    match &input.kind {
        NodeKind::Append(append) => Some((append, sort)),
        _ => None,
    }
}

/// Whether the transition states of parts of a group can be combined, and computed once for each partition.
fn combinable(a: &AggregateNode) -> bool {
    let sub_query = |e: &BoundExpr| e.any(&mut |x| matches!(x.kind, ExprKind::SubPlan(_)));
    a.split == AggSplit::Simple
        && a.grouping_sets.is_none()
        && a.aggs.iter().all(|c| {
            c.agg < 16384 && !c.distinct && c.order_by.is_empty() && c.direct_args.is_empty() && pgarbor_types::agg::combinable(&c.name)
        })
        // A sub-query belongs to one node of the plan.
        && !a.aggs.iter().flat_map(|c| c.args.iter().chain(c.filter.iter())).chain(&a.group_keys).chain(&a.having).any(sub_query)
}

/// The sum of `estimates` with the price of passing their rows through an Append.
fn appended(estimates: &[Estimate], width: u32, hashed: bool) -> Result<Estimate> {
    let rows = estimates.iter().map(|e| e.rows).sum();
    let mut est = cost::cost_node("append", rows, width, estimates)?;
    // Hashed parts are read one after the other, so the first row comes after the first part.
    if hashed {
        est.startup_cost = estimates.first().map_or(0.0, |e| e.startup_cost);
    }
    Ok(est)
}

fn step(input: &Estimate, strategy: AggStrategy, rows: f64, groups: f64, keys: usize, work: f64) -> Cost {
    let cost = Cost { startup: input.startup_cost, total: input.total_cost };
    match strategy {
        AggStrategy::Sorted => cost.grouped(rows, groups, keys, work, true),
        _ => cost.hashed(rows, groups, keys, work),
    }
}

/// `node`, an aggregate over the partitions of `tables` partitioned tables, as partial aggregates and a final one, if that
/// is cheaper.
pub(crate) fn split(st: &mut PlannerState, level: u32, mut node: PlanNode) -> Result<PlanNode> {
    let NodeKind::Aggregate(a) = &node.kind else { return Ok(node) };
    let Some((append, sort)) = partitions(a) else { return Ok(node) };
    if append.children.len() < 2 || !append.rels.iter().any(|rt| st.partitioned_scans.contains_key(&(level, *rt))) || !combinable(a) {
        return Ok(node);
    }
    let sorted = matches!(a.strategy, AggStrategy::Sorted);
    // What the parts are merged by.
    let merge = match sort {
        _ if !sorted => Vec::new(),
        Some(keys) => keys.clone(),
        None => append.merge.clone(),
    };
    if sorted && merge.is_empty() && !a.group_keys.is_empty() {
        return Ok(node);
    }
    // A transition function each, and a combine function each where the states of the parts come together.
    let (keys, work) = (a.group_keys.len(), a.aggs.len() as f64);
    let groups = a.expected_groups.iter().sum::<f64>().max(1.0);
    let width = a.input.est.width;
    let input_rows = a.input.est.rows.max(1.0);
    let whole = step(&a.input.est, a.strategy, input_rows, groups, keys, work);
    let mut parts = Vec::with_capacity(append.children.len());
    for child in &append.children {
        let rows = child.est.rows.max(1.0);
        let mut input = child.est;
        if sort.is_some() {
            input.total_cost += 2.0 * cost::CPU_OPERATOR_COST * rows * rows.max(2.0).log2();
            input.startup_cost = input.total_cost;
        }
        let part_groups = if keys == 0 { 1.0 } else { groups.min(rows) };
        let cost = step(&input, a.strategy, rows, part_groups, keys, work);
        parts.push(Estimate { startup_cost: cost.startup, total_cost: cost.total, rows: part_groups, width });
    }
    let together = appended(&parts, width, !sorted)?;
    let mut finish = step(&together, a.strategy, together.rows, groups, keys, work);
    if !merge.is_empty() {
        finish.total += 2.0 * cost::CPU_OPERATOR_COST * together.rows * (parts.len() as f64).log2();
    }
    // PG keeps the plan in one step unless this one is noticeably cheaper.
    if finish.total * 1.01 >= whole.total {
        return Ok(node);
    }

    let NodeKind::Aggregate(a) = &mut node.kind else { return Ok(node) };
    let mut input = std::mem::replace(&mut a.input, empty());
    let shell = match input.kind {
        NodeKind::Sort(mut s) => {
            let below = std::mem::replace(&mut s.input, empty());
            let shell = PlanNode { kind: NodeKind::Sort(s), ..input };
            input = below;
            Some(shell)
        }
        kind => {
            input.kind = kind;
            None
        }
    };
    let NodeKind::Append(mut append) = input.kind else { return Err(PgError::internal("a partitioned scan is not an Append")) };
    let mut combine = a.clone();
    let mut one = a.clone();
    one.split = AggSplit::Partial;
    one.having = None;
    for (child, est) in std::mem::take(&mut append.children).into_iter().zip(&parts) {
        let mut one = one.clone();
        one.expected_groups = vec![est.rows];
        one.input = match &shell {
            Some(shell) => {
                let mut sorted = shell.clone();
                sorted.est = Estimate { rows: child.est.rows, ..sorted.est };
                if let NodeKind::Sort(s) = &mut sorted.kind {
                    s.input = child;
                }
                sorted
            }
            None => child,
        };
        let mut part = st.new_node(NodeKind::Aggregate(one), node.out.clone());
        part.vars = node.vars.clone();
        part.ordering = node.ordering.clone();
        part.est = *est;
        append.children.push(part);
    }
    // The Append has states, not the rows of the table: the table itself takes no name in EXPLAIN.
    append.rels.clear();
    append.merge = merge;
    let mut joined = st.new_node(NodeKind::Append(append), node.out.clone());
    joined.vars = node.vars.clone();
    joined.ordering = node.ordering.clone();
    joined.est = together;
    combine.split = AggSplit::Final;
    combine.input = joined;
    node.kind = NodeKind::Aggregate(combine);
    node.est = Estimate { startup_cost: finish.startup, total_cost: finish.total, ..node.est };
    Ok(node)
}
