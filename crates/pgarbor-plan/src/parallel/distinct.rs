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

/// Derive merge sort keys from a presorted `IndexScan` (optionally beneath a `Project`)
/// after `setrefs::finalize` has cleared `PlanNode::ordering`.
fn index_order_keys(node: &PlanNode) -> Option<Vec<SortKeySpec>> {
    let (scan, proj) = match &node.kind {
        NodeKind::IndexScan(s) => (s, None),
        NodeKind::Project(p) => match &p.input.kind {
            NodeKind::IndexScan(s) => (s, Some(p.exprs.as_slice())),
            _ => return None,
        },
        _ => return None,
    };
    let rev = scan.direction == crate::plan::ScanDirection::Backward;
    let mut out = Vec::with_capacity(scan.index.keys.len());
    for k in &scan.index.keys {
        let col = usize::try_from(k.column?).ok()?.checked_sub(1)?;
        let slot = match proj {
            Some(exprs) => exprs.iter().position(|e| matches!(e.kind, ExprKind::InputRef(i) if i as usize == col))?,
            None => col,
        };
        let ty = node.out.get(slot)?.ty;
        let mut expr = BoundExpr::new(ExprKind::InputRef(slot as u32), ty);
        expr.collation = k.collation;
        out.push(SortKeySpec {
            expr,
            descending: k.descending ^ rev,
            nulls_first: k.nulls_first ^ rev,
            collation: k.collation,
            using_op: None,
        });
    }
    (!out.is_empty()).then_some(out)
}

/// If `node` is an unfiltered `IndexScan` (optionally beneath a `Project`) whose index is too small
/// for a parallel index scan, build the equivalent `SeqScan` node so `split_distinct` can consider
/// a `Parallel Seq Scan` (matching PG `create_plain_partial_paths` + `create_partial_distinct_paths`).
fn seq_scan_fallback(cx: Cx<'_, '_>, node: &PlanNode) -> Result<Option<(PlanNode, super::Partial)>> {
    let (scan, proj) = match &node.kind {
        NodeKind::IndexScan(s) => (s, None),
        NodeKind::Project(p) => match &p.input.kind {
            NodeKind::IndexScan(s) => (s, Some(p)),
            _ => return Ok(None),
        },
        _ => return Ok(None),
    };
    if !scan.index_cond.is_empty() || scan.filter.is_some() || scan.method.is_some() || scan.with_rowid || !scan.system.is_empty() {
        return Ok(None);
    }
    let Some(rel) = crate::relstats::RelEstimate::of(cx.st, scan.table.oid)? else { return Ok(None) };
    let seq = crate::plan::SeqScan {
        table: scan.table.clone(),
        filter: None,
        sample: None,
        tid: None,
        with_rowid: false,
        system: Vec::new(),
        needed: scan.needed.clone(),
    };
    let mut seq_node = PlanNode::new(NodeKind::SeqScan(seq), match proj {
        Some(p) => p.input.out.clone(),
        None => node.out.clone(),
    });
    seq_node.vars = match proj {
        Some(p) => p.input.vars.clone(),
        None => node.vars.clone(),
    };
    seq_node.level = match proj {
        Some(p) => p.input.level,
        None => node.level,
    };
    let base_seq_cost = rel.pages + rel.tuples * TUPLE;
    let proj_cost = match proj {
        Some(p) => {
            p.exprs.iter().map(|e| crate::qual_order::per_row(cx.st.ctx.env, &cx.st.subplans, e) * OPERATOR).sum::<f64>()
                * rel.tuples
        }
        None => 0.0,
    };
    seq_node.est = Estimate {
        startup_cost: 0.0,
        total_cost: base_seq_cost + proj_cost,
        rows: rel.tuples.max(1.0),
        width: node.est.width,
    };
    let candidate = match proj {
        Some(p) => {
            let mut wrapped = node.clone_without_children(NodeKind::Project(Box::new(crate::plan::ProjectNode::new(seq_node, p.exprs.clone()))));
            wrapped.ordering.clear();
            wrapped.est = Estimate { startup_cost: 0.0, total_cost: base_seq_cost + proj_cost, rows: rel.tuples.max(1.0), width: node.est.width };
            wrapped
        }
        None => seq_node,
    };
    let Some(shared) = partial(cx, &candidate)? else { return Ok(None) };
    Ok(Some((candidate, shared)))
}

pub(super) fn split_distinct(cx: Cx<'_, '_>, node: &mut PlanNode) -> Result<bool> {
    let p = cx.st.ctx.options.parallel.clone();
    let NodeKind::Distinct(d) = &node.kind else { return Ok(false) };
    // DISTINCT ON keeps the first row of each key, which the participants cannot tell.
    if d.key_slots.len() != d.input.out.len() || d.key_slots.is_empty() || !runs_in_worker(cx, node) {
        return Ok(false);
    }
    let presorted_keys = if matches!(d.strategy, DistinctStrategy::Sorted) && !matches!(d.input.kind, NodeKind::Sort(_)) {
        if !d.input.ordering.is_empty() {
            Some(d.input.ordering.clone())
        } else {
            index_order_keys(&d.input)
        }
    } else {
        None
    };
    let presorted = presorted_keys.is_some();
    let below = match (&d.strategy, &d.input.kind) {
        (DistinctStrategy::Hashed, _) => &d.input,
        (DistinctStrategy::Sorted, NodeKind::Sort(s)) if s.limit.is_none() && s.presorted == 0 => &s.input,
        (DistinctStrategy::Sorted, _) if presorted => &d.input,
        _ => return Ok(false),
    };
    let (seq_fallback, shared, use_presorted) = match partial(cx, below)? {
        Some(shared) => (None, shared, presorted),
        None => match seq_scan_fallback(cx, below)? {
            Some((seq, shared)) => (Some(seq), shared, false),
            None => return Ok(false),
        },
    };
    let (est, input, columns) = (node.est, seq_fallback.as_ref().map_or(below.est, |n| n.est), d.key_slots.len() as f64);
    let worker_input = shared.cost(input.total_cost);
    let read = (input.rows / shared.divisor).max(1.0);
    let kept = est.rows.min(read).max(1.0);
    // Hashing then sorting what is left, or sorting everything, or already ordered: the cheapest one.
    let hashed = worker_input + OPERATOR * columns * read + TUPLE * kept + sorting(kept);
    let sorted = worker_input + if use_presorted { 0.0 } else { sorting(read) } + OPERATOR * columns * read;
    let hash = !use_presorted && cx.st.ctx.options.enable_hashagg && hashed < sorted;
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
        _ if use_presorted => presorted_keys.unwrap_or_default(),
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
    let mut scan = match (seq_fallback, below.kind) {
        (Some(seq), _) => seq,
        (None, NodeKind::Sort(s)) if strategy == DistinctStrategy::Sorted => s.input,
        (None, kind) => PlanNode { kind, ..below },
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
    } else if use_presorted {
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
