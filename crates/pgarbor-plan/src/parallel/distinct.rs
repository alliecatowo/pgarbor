//! Parallel DISTINCT (PG `create_partial_distinct_paths`): each participant removes its own duplicates and sorts what
//! is left, `Gather Merge` merges that, and one `Unique` above removes the duplicates between participants.

use pgarbor_common::Result;
use pgarbor_sql::ir::{BoundExpr, ExprKind};

use super::{gather, partial, per_worker, runs_in_worker, take, Cx};
use crate::plan::{DistinctNode, DistinctStrategy, Estimate, NodeKind, PlanNode, Prop, PropValue, SortKeySpec, SortNode};

/// The comparison of one operator on one row.
const OPERATOR: f64 = 0.0025;
/// The handling of one row.
const TUPLE: f64 = 0.01;

fn sorting(rows: f64) -> f64 {
    let rows = rows.max(2.0);
    2.0 * OPERATOR * rows * rows.log2() + OPERATOR * rows
}

pub(super) fn split_distinct(cx: Cx<'_, '_>, node: &mut PlanNode) -> Result<bool> {
    let p = cx.st.ctx.options.parallel.clone();
    let NodeKind::Distinct(d) = &node.kind else { return Ok(false) };
    // DISTINCT ON keeps the first row of each key, which the participants cannot tell.
    if d.key_slots.len() != d.input.out.len() || d.key_slots.is_empty() || !runs_in_worker(cx, node) {
        return Ok(false);
    }
    let presorted = matches!(d.strategy, DistinctStrategy::Sorted)
        && !matches!(d.input.kind, NodeKind::Sort(_))
        && !d.input.ordering.is_empty();
    let below = match (&d.strategy, &d.input.kind) {
        (DistinctStrategy::Hashed, _) => &d.input,
        (DistinctStrategy::Sorted, NodeKind::Sort(s)) if s.limit.is_none() && s.presorted == 0 => &s.input,
        (DistinctStrategy::Sorted, _) if presorted => &d.input,
        _ => return Ok(false),
    };
    let Some(shared) = partial(cx, below)? else { return Ok(false) };
    let (est, input, columns) = (node.est, below.est, d.key_slots.len() as f64);
    let worker_input = shared.cost(input.total_cost);
    let read = (input.rows / shared.divisor).max(1.0);
    let kept = est.rows.min(read).max(1.0);
    // Hashing then sorting what is left, or sorting everything, or already ordered: the cheapest one.
    let hashed = worker_input + OPERATOR * columns * read + TUPLE * kept + sorting(kept);
    let sorted = worker_input + if presorted { 0.0 } else { sorting(read) } + OPERATOR * columns * read;
    let hash = !presorted && cx.st.ctx.options.enable_hashagg && hashed < sorted;
    let worker_cost = if hash { hashed } else { sorted };
    let gathered_rows = (kept * shared.divisor).min(input.rows).max(1.0);
    let merge = gathered_rows * 2.0 * OPERATOR * f64::from(shared.workers + 1).log2();
    let gather_cost = worker_cost + p.setup_cost + p.tuple_cost * 1.05 * gathered_rows + merge;
    let total = gather_cost + OPERATOR * columns * gathered_rows;
    if total >= est.total_cost * 1.01 {
        return Ok(false);
    }

    let mut final_node = take(node);
    // The steps in between pass the rows through, so each looks like the DISTINCT it replaces.
    let template = final_node.clone_without_children(NodeKind::ValuesScan(crate::plan::ValuesScan::new(Vec::new(), None)));
    let NodeKind::Distinct(d) = final_node.kind else { return Ok(false) };
    let DistinctNode { strategy, input: below, key_slots, collations } = *d;
    let keys: Vec<SortKeySpec> = match &below.kind {
        NodeKind::Sort(s) if strategy == DistinctStrategy::Sorted => s.keys.clone(),
        _ if presorted => below.ordering.clone(),
        _ => key_slots
            .iter()
            .zip(&collations)
            .filter_map(|(&slot, &collation)| {
                let col = below.out.get(slot as usize)?;
                let mut expr = BoundExpr::new(ExprKind::InputRef(slot), col.ty);
                expr.collation = collation;
                Some(SortKeySpec { expr, descending: false, nulls_first: false, collation, using_op: None })
            })
            .collect(),
    };
    // The names of the keys: those of the Sort this replaces, or the grouping keys of the hash table.
    let sorted_by = match &below.kind {
        NodeKind::Sort(_) if strategy == DistinctStrategy::Sorted => below.props.iter().find(|prop| prop.key == "Sort Key"),
        _ => None,
    };
    let sorted_by = sorted_by.map(|prop| prop.value.clone());
    let names = template.props.iter().find(|prop| prop.key == "Group Key").map(|prop| prop.value.clone());
    // A sort above the hash table gets its keys passed up, which shows what is not a column in parentheses.
    let mut sort_names = names.clone();
    if let Some(value) = &mut sort_names {
        super::passed_up(value);
    }
    let mut scan = match below.kind {
        NodeKind::Sort(s) if strategy == DistinctStrategy::Sorted => s.input,
        kind => PlanNode { kind, ..below },
    };
    per_worker(&mut scan, shared.divisor);
    let shape = |kind: NodeKind, rows: f64, total: f64| {
        let mut made = template.clone_without_children(kind);
        made.props.retain(|prop| prop.key == "Output");
        made.est = Estimate { startup_cost: total, total_cost: total, rows: rows.round().max(1.0), ..est };
        made
    };
    let unique = |strategy, input| {
        NodeKind::Distinct(Box::new(DistinctNode { strategy, input, key_slots: key_slots.clone(), collations: collations.clone() }))
    };
    let sort = |input| NodeKind::Sort(Box::new(SortNode { input, keys: keys.clone(), limit: None, presorted: 0 }));
    let sort_key = Prop { key: "Sort Key".to_string(), value: sorted_by.or(sort_names).unwrap_or_else(|| PropValue::List(Vec::new())) };
    let partial_node = if hash {
        let mut table = shape(unique(DistinctStrategy::Hashed, scan), kept, worker_cost);
        table.props.extend(names.map(|value| Prop { key: "Group Key".to_string(), value }));
        let mut sorted_table = shape(sort(table), kept, worker_cost);
        sorted_table.props.push(sort_key);
        sorted_table
    } else if presorted {
        shape(unique(DistinctStrategy::Sorted, scan), kept, worker_cost)
    } else {
        let mut sorted_input = shape(sort(scan), read, worker_cost);
        sorted_input.props.push(sort_key);
        shape(unique(DistinctStrategy::Sorted, sorted_input), kept, worker_cost)
    };
    let mut gathered = gather(partial_node, shared.workers, false, keys, false, p.append);
    gathered.est = Estimate { startup_cost: gather_cost - merge, total_cost: gather_cost, rows: gathered_rows.round(), ..est };
    let mut top = template.clone_without_children(unique(DistinctStrategy::Sorted, gathered));
    top.props.retain(|prop| prop.key != "Group Key");
    top.est = Estimate { startup_cost: gather_cost - merge, total_cost: total, ..est };
    *node = top;
    Ok(true)
}
