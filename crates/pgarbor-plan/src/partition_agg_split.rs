//! Partial/final partitionwise aggregate splitting, costing, and logical partition-key checks.

use pgarbor_catalog::partition::{keeps_byte_order, key_items};
use pgarbor_common::{PgError, Result};
use pgarbor_sql::ir::{BoundExpr, ExprKind};
use pgarbor_types::{compare, oids};

use crate::context::PlannerState;
use crate::cost;
use crate::logical::{LogicalAggregate, LogicalNode, LogicalPlan, ScanSource};
use crate::paths::Path;
use crate::plan::{AggSplit, AggStrategy, AggregateNode, AppendNode, Estimate, NodeKind, PlanNode, SortKeySpec, SortNode};
use crate::scan_cost::Cost;

use super::{covers, empty, PartNode};

/// Whether a hidden `Project` between an aggregate/sort and an `Append` can be pushed down to each partition.
fn pushable_project(node: &PlanNode) -> bool {
    let NodeKind::Project(p) = &node.kind else { return false };
    p.shown.is_none()
        && p.scan.is_none()
        && !p.exprs.iter().any(|e| {
            e.any(&mut |x| matches!(x.kind, ExprKind::SubPlan(_))) || crate::pushdown::is_volatile(e)
        })
}

/// Take the Append, and the sort and hidden projection over it if any, from below `a`.
pub(super) fn take_append(a: &mut AggregateNode) -> Result<(AppendNode, Option<PlanNode>, Option<PlanNode>)> {
    let mut input = std::mem::replace(&mut a.input, empty());
    // A sort below the aggregate is done for each partition.
    let sort_shell = match input.kind {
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
    let proj_shell = if pushable_project(&input) {
        match input.kind {
            NodeKind::Project(mut p) => {
                let below = std::mem::replace(&mut p.input, empty());
                let shell = PlanNode { kind: NodeKind::Project(p), ..input };
                input = below;
                Some(shell)
            }
            _ => None,
        }
    } else {
        None
    };
    let NodeKind::Append(append) = input.kind else { return Err(PgError::internal("a partitioned scan is not an Append")) };
    Ok((append, sort_shell, proj_shell))
}

/// The Append of partitions below an aggregate, with or without a sort and/or hidden projection over it.
pub(super) fn partitions(a: &AggregateNode) -> Option<(&AppendNode, Option<&Vec<SortKeySpec>>)> {
    let (input, sort) = match &a.input.kind {
        NodeKind::Sort(s) if s.limit.is_none() => (&s.input, Some(&s.keys)),
        _ => (&a.input, None),
    };
    let input = if pushable_project(input) {
        match &input.kind {
            NodeKind::Project(p) => &p.input,
            _ => input,
        }
    } else {
        input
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

/// The sum of `estimates` with the price of passing their rows through an Append (PG `cost_append`:
/// `APPEND_CPU_COST_MULTIPLIER = 0.5`).
fn appended(estimates: &[Estimate], width: u32, hashed: bool) -> Result<Estimate> {
    let rows: f64 = estimates.iter().map(|e| e.rows).sum();
    let mut est = cost::cost_node("append", rows, width, estimates)?;
    // Align with PG `cost_append` (`APPEND_CPU_COST_MULTIPLIER = 0.5`, half of `CPU_TUPLE_COST`).
    est.total_cost -= 0.5 * cost::cpu_tuple_cost() * est.rows;
    // Hashed parts are read one after the other, so the first row comes after the first part.
    if hashed {
        est.startup_cost = estimates.first().map_or(0.0, |e| e.startup_cost);
    }
    Ok(est)
}

pub(super) fn step(input: &Estimate, strategy: AggStrategy, rows: f64, groups: f64, keys: usize, work: f64) -> Cost {
    let cost = Cost { startup: input.startup_cost, total: input.total_cost };
    match strategy {
        // PG 18.7 `costsize.c::cost_group` (no aggregates) does not add `cpu_tuple_cost * numGroups`.
        AggStrategy::Sorted => cost.grouped(rows, groups, keys, work, work > 0.0),
        _ => cost.hashed(rows, groups, keys, work),
    }
}

/// Whether a logical aggregate can be split into partial and final combinable steps.
pub(crate) fn can_split_logical(a: &LogicalAggregate) -> bool {
    let sub_query = |e: &BoundExpr| e.any(&mut |x| matches!(x.kind, ExprKind::SubPlan(_) | ExprKind::SubLink(_)));
    a.grouping_sets.is_none()
        && !a.aggrefs.is_empty()
        && a.aggrefs.iter().all(|e| match &e.kind {
            ExprKind::Aggref(c) => {
                c.agg < 16384
                    && !c.distinct
                    && c.order_by.is_empty()
                    && c.direct_args.is_empty()
                    && pgarbor_types::agg::combinable(&c.name)
                    && !c.args.iter().chain(c.filter.as_deref()).any(sub_query)
            }
            _ => false,
        })
        && !a.group_exprs.iter().chain(&a.having).any(sub_query)
}

/// Whether `keys` covers the full partition key of at least one partitioned base relation read by `lp`.
/// In that case each partition holds a disjoint subset of the non-NULL group keys (even across outer joins).
pub(crate) fn key_is_partition_key(st: &PlannerState, lp: &LogicalPlan, keys: &[BoundExpr]) -> bool {
    key_is_partition_key_inner(st, lp, keys, false)
}

/// Whether `keys` covers the full partition key of at least one non-nullable partitioned base relation read by `lp`.
pub(crate) fn key_is_non_nullable_partition_key(st: &PlannerState, lp: &LogicalPlan, keys: &[BoundExpr]) -> bool {
    key_is_partition_key_inner(st, lp, keys, true)
}

fn key_is_partition_key_inner(
    st: &PlannerState,
    lp: &LogicalPlan,
    keys: &[BoundExpr],
    skip_nullable_join_sides: bool,
) -> bool {
    if keys.is_empty() {
        return false;
    }
    fn walk(st: &PlannerState, lp: &LogicalPlan, keys: &[BoundExpr], skip_nullable_join_sides: bool) -> bool {
        match &lp.node {
            LogicalNode::Scan(scan) => {
                let ScanSource::Table { table, is_virtual: false } = &scan.source else { return false };
                let snap = st.ctx.env.snapshot();
                let Some(rel) = snap.relation(table.oid) else { return false };
                let Some(key) = &rel.partition_key else { return false };
                if key.columns.is_empty() || key.columns.iter().any(|&a| a <= 0) || keeps_byte_order(st.ctx.env, rel) {
                    return false;
                }
                let items = key_items(st.ctx.env, rel);
                if items.len() != key.columns.len() {
                    return false;
                }
                let exprs: Vec<BoundExpr> = key
                    .columns
                    .iter()
                    .zip(&items)
                    .filter_map(|(&a, item)| {
                        rel.columns
                            .iter()
                            .find(|c| c.attnum == a)
                            .map(|c| BoundExpr::column(0, scan.rt_index, c.attnum, c.type_id).collated(item.collation))
                    })
                    .collect();
                exprs.len() == key.columns.len() && covers(st, keys, &PartNode::join(Some(exprs)))
            }
            LogicalNode::Join(j) => {
                if !skip_nullable_join_sides {
                    walk(st, &j.left, keys, false) || walk(st, &j.right, keys, false)
                } else {
                    match j.join_type {
                        crate::plan::JoinType::Left | crate::plan::JoinType::Anti => walk(st, &j.left, keys, true),
                        crate::plan::JoinType::Right | crate::plan::JoinType::RightAnti => {
                            walk(st, &j.right, keys, true)
                        }
                        crate::plan::JoinType::Full => false,
                        crate::plan::JoinType::Inner
                        | crate::plan::JoinType::Semi
                        | crate::plan::JoinType::RightSemi => {
                            walk(st, &j.left, keys, true) || walk(st, &j.right, keys, true)
                        }
                    }
                }
            }
            LogicalNode::Filter(f) => walk(st, &f.input, keys, skip_nullable_join_sides),
            LogicalNode::Project(p) => walk(st, &p.input, keys, skip_nullable_join_sides),
            LogicalNode::Sort(s) => walk(st, &s.input, keys, skip_nullable_join_sides),
            LogicalNode::Limit(l) => walk(st, &l.input, keys, skip_nullable_join_sides),
            LogicalNode::Distinct(d) => walk(st, &d.input, keys, skip_nullable_join_sides),
            LogicalNode::Window(w) => walk(st, &w.input, keys, skip_nullable_join_sides),
            LogicalNode::Aggregate(a) => walk(st, &a.input, keys, skip_nullable_join_sides),
            LogicalNode::LockRows(l) => walk(st, &l.input, keys, skip_nullable_join_sides),
            LogicalNode::BindCtes(b) => walk(st, &b.input, keys, skip_nullable_join_sides),
            LogicalNode::SetOp(_) => false,
        }
    }
    walk(st, lp, keys, skip_nullable_join_sides)
}

fn keys_hashable(st: &PlannerState, keys: &[BoundExpr]) -> bool {
    keys.iter().all(|g| {
        !matches!(g.ty.oid, oids::BIT | oids::VARBIT) && compare::is_hashable(st.ctx.env, g.ty).unwrap_or(false)
    })
}

fn keys_sortable(st: &PlannerState, keys: &[BoundExpr]) -> bool {
    keys.iter().all(|g| compare::is_orderable(st.ctx.env, g.ty).unwrap_or(false))
}

pub(super) fn sort_cost(rows: f64) -> Cost {
    let rows = rows.max(1.0);
    let cmp = 2.0 * cost::cpu_operator_cost() * rows * rows.max(2.0).log2();
    Cost { startup: cmp, total: cmp + cost::cpu_operator_cost() * rows }
}

fn part_group_est(groups: f64, keys: usize, rows: f64, total_rows: f64, part_key_grouped: bool) -> f64 {
    if keys == 0 {
        1.0
    } else if part_key_grouped && total_rows > 0.0 {
        (groups * rows / total_rows).ceil().max(1.0).min(rows)
    } else {
        groups.min(rows)
    }
}

/// Price `Finalize GroupAggregate -> Sort -> Append -> Partial HashAggregate` over partition `parts`.
pub(crate) fn estimate_hash_sort_split(
    parts: &[std::rc::Rc<Path>],
    groups: f64,
    keys: usize,
    work: f64,
    width: f64,
    part_key_grouped: bool,
) -> Result<Cost> {
    let total_rows: f64 = parts.iter().map(|p| p.rows.max(1.0)).sum();
    let mut ests = Vec::with_capacity(parts.len());
    for p in parts {
        let rows = p.rows.max(1.0);
        let part_groups = part_group_est(groups, keys, rows, total_rows, part_key_grouped);
        let cost = Cost { startup: p.cost.startup, total: p.cost.total }.hashed(rows, part_groups, keys, work);
        ests.push(Estimate { startup_cost: cost.startup, total_cost: cost.total, rows: part_groups, width: width as u32 });
    }
    let together = appended(&ests, width as u32, true)?;
    let sort = sort_cost(together.rows);
    let sort_est = Estimate {
        startup_cost: together.total_cost + sort.startup,
        total_cost: together.total_cost + sort.total,
        rows: together.rows,
        width: width as u32,
    };
    Ok(step(&sort_est, AggStrategy::Sorted, together.rows, groups, keys, work))
}

/// Price `Finalize HashAggregate -> Append -> Partial HashAggregate` over partition `parts`.
pub(crate) fn estimate_hash_split(
    parts: &[std::rc::Rc<Path>],
    groups: f64,
    keys: usize,
    work: f64,
    width: f64,
    part_key_grouped: bool,
) -> Result<Cost> {
    let total_rows: f64 = parts.iter().map(|p| p.rows.max(1.0)).sum();
    let mut ests = Vec::with_capacity(parts.len());
    for p in parts {
        let rows = p.rows.max(1.0);
        let part_groups = part_group_est(groups, keys, rows, total_rows, part_key_grouped);
        let cost = Cost { startup: p.cost.startup, total: p.cost.total }.hashed(rows, part_groups, keys, work);
        ests.push(Estimate { startup_cost: cost.startup, total_cost: cost.total, rows: part_groups, width: width as u32 });
    }
    let together = appended(&ests, width as u32, true)?;
    Ok(step(&together, AggStrategy::Hashed, together.rows, groups, keys, work))
}

fn default_sort_keys(keys: &[BoundExpr]) -> Vec<SortKeySpec> {
    keys.iter()
        .map(|expr| SortKeySpec { expr: expr.clone(), descending: false, nulls_first: false, collation: 0, using_op: None })
        .collect()
}

/// `node`, an aggregate over the partitions of a table, as partial aggregates and a final one, if that is cheaper.
pub(super) fn split(st: &mut PlannerState, mut node: PlanNode, merge_ordered: bool, part_key_grouped: bool) -> Result<PlanNode> {
    let NodeKind::Aggregate(a) = &node.kind else { return Ok(node) };
    let Some((append, sort)) = partitions(a) else { return Ok(node) };
    if append.children.len() < 2 || !combinable(a) {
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
    let total_child_rows: f64 = append.children.iter().map(|c| c.est.rows.max(1.0)).sum();
    let whole = step(&a.input.est, a.strategy, input_rows, groups, keys, work);
    let mut parts = Vec::with_capacity(append.children.len());
    let mut sort_ests = Vec::with_capacity(append.children.len());
    for child in &append.children {
        let rows = child.est.rows.max(1.0);
        let mut input = child.est;
        if sort.is_some() {
            let s = sort_cost(rows);
            input.total_cost += s.startup;
            input.startup_cost = input.total_cost;
            input.total_cost += s.total - s.startup;
            sort_ests.push(input);
        }
        let part_groups = part_group_est(groups, keys, rows, total_child_rows, part_key_grouped);
        let cost = step(&input, a.strategy, rows, part_groups, keys, work);
        parts.push(Estimate { startup_cost: cost.startup, total_cost: cost.total, rows: part_groups, width });
    }
    let mut together = appended(&parts, width, !sorted)?;
    // PG 18.7 `costsize.c::cost_merge_append`: MergeAppend startup sums all child startup costs plus heap
    // creation cost (`2 * cpu_operator_cost * N * log2(N)`), and total adds the same heap creation and
    // per-tuple heap maintenance cost (`tuples * 2 * cpu_operator_cost * log2(N)`).
    if !merge.is_empty() {
        let n_streams = (parts.len().max(2)) as f64;
        let log_n = n_streams.log2();
        let heap_startup = 2.0 * cost::cpu_operator_cost() * n_streams * log_n;
        let child_startup: f64 = parts.iter().map(|p| p.startup_cost).sum();
        together.startup_cost = child_startup + heap_startup;
        together.total_cost += heap_startup + 2.0 * cost::cpu_operator_cost() * together.rows * log_n;
    }
    let finish = step(&together, a.strategy, together.rows, groups, keys, work);
    // As PG `add_path`: totals within a percent of each other leave it to the startup costs, and where those are
    // close too, to whichever total is lower.
    let near = |x: f64, y: f64| x <= y * 1.01 && y <= x * 1.01;
    let beats = |cand: Cost, base: Cost| {
        if near(cand.total, base.total) && !near(cand.startup, base.startup) {
            cand.startup < base.startup
        } else {
            cand.total < base.total
        }
    };

    // Consider `Finalize GroupAggregate -> Sort -> Append -> Partial HashAggregate`:
    // - for `Sorted` over `Sort(Append)` when hashing is enabled, this avoids sorting every partition's base rows;
    // - for `Hashed` over `Append` when sorting is enabled, keep this ordered plan when its total cost is within
    //   1% (`STD_FUZZ_FACTOR`) of `Finalize HashAggregate`, or when `merge_ordered` makes `Sort -> Finalize HashAggregate`
    //   pay the same sort with a higher startup cost.
    let hash_sort_plan = if !a.aggs.is_empty()
        && !a.group_keys.is_empty()
        && st.ctx.options.enable_hashagg
        && st.ctx.options.enable_sort
        && keys_hashable(st, &a.group_keys)
        && keys_sortable(st, &a.group_keys)
    {
        let (h_parts, h_together) = if sorted {
            let mut h_parts = Vec::with_capacity(append.children.len());
            for child in &append.children {
                let rows = child.est.rows.max(1.0);
                let part_groups = part_group_est(groups, keys, rows, total_child_rows, part_key_grouped);
                let cost = step(&child.est, AggStrategy::Hashed, rows, part_groups, keys, work);
                h_parts.push(Estimate { startup_cost: cost.startup, total_cost: cost.total, rows: part_groups, width });
            }
            let h_together = appended(&h_parts, width, true)?;
            (h_parts, h_together)
        } else {
            (parts.clone(), together)
        };
        let s = sort_cost(h_together.rows);
        let sort_est = Estimate {
            startup_cost: h_together.total_cost + s.startup,
            total_cost: h_together.total_cost + s.total,
            rows: h_together.rows,
            width,
        };
        let hs_finish = step(&sort_est, AggStrategy::Sorted, h_together.rows, groups, keys, work);
        let use_hash_sort = if sorted {
            sort.is_some() && beats(hs_finish, finish) && beats(hs_finish, whole)
        } else if merge_ordered {
            let gs = sort_cost(groups);
            let sorted_final_hash = Cost { startup: finish.total + gs.startup, total: finish.total + gs.total };
            hs_finish.total <= sorted_final_hash.total * 1.01
                && (hs_finish.startup < sorted_final_hash.startup || hs_finish.total < sorted_final_hash.total)
        } else {
            hs_finish.total <= finish.total * 1.01
        };
        if use_hash_sort {
            let sort_keys = match sort {
                Some(keys) => keys.clone(),
                None => default_sort_keys(&a.group_keys),
            };
            Some((h_parts, h_together, sort_est, hs_finish, sort_keys))
        } else {
            None
        }
    } else {
        None
    };

    if let Some((h_parts, h_together, sort_est, hs_finish, sort_keys)) = hash_sort_plan {
        let NodeKind::Aggregate(a) = &mut node.kind else { return Ok(node) };
        let (mut append, _shell, proj_shell) = take_append(a)?;
        let mut combine = a.clone();
        let mut one = a.clone();
        one.strategy = AggStrategy::Hashed;
        one.split = AggSplit::Partial;
        one.having = None;
        for (child, est) in std::mem::take(&mut append.children).into_iter().zip(&h_parts) {
            let mut one = one.clone();
            one.expected_groups = vec![est.rows];
            one.input = match &proj_shell {
                Some(proj) => {
                    let mut projected = proj.clone();
                    projected.est = Estimate {
                        rows: child.est.rows,
                        startup_cost: child.est.startup_cost,
                        total_cost: child.est.total_cost,
                        width: projected.est.width,
                    };
                    if let NodeKind::Project(p) = &mut projected.kind {
                        p.input = child;
                    }
                    projected
                }
                None => child,
            };
            let mut part = st.new_node(NodeKind::Aggregate(one), node.out.clone());
            part.vars = node.vars.clone();
            part.ordering = Vec::new();
            part.est = *est;
            append.children.push(part);
        }
        append.rels.clear();
        append.prune = None;
        append.merge.clear();
        let mut joined = st.new_node(NodeKind::Append(append), node.out.clone());
        joined.vars = node.vars.clone();
        joined.ordering = Vec::new();
        joined.est = h_together;
        let mut sorted_node = st.new_node(
            NodeKind::Sort(Box::new(SortNode { input: joined, keys: sort_keys.clone(), limit: None, presorted: 0 })),
            node.out.clone(),
        );
        sorted_node.vars = node.vars.clone();
        sorted_node.ordering = sort_keys.clone();
        sorted_node.est = sort_est;
        combine.strategy = AggStrategy::Sorted;
        combine.split = AggSplit::Final;
        combine.input = sorted_node;
        node.kind = NodeKind::Aggregate(combine);
        node.ordering = sort_keys;
        node.est = Estimate { startup_cost: hs_finish.startup, total_cost: hs_finish.total, ..node.est };
        return Ok(node);
    }

    if !beats(finish, whole) {
        return Ok(node);
    }

    let NodeKind::Aggregate(a) = &mut node.kind else { return Ok(node) };
    let (mut append, shell, proj_shell) = take_append(a)?;
    let (part_split, final_split) = if a.aggs.is_empty() {
        (AggSplit::Simple, AggSplit::Simple)
    } else {
        (AggSplit::Partial, AggSplit::Final)
    };
    let mut combine = a.clone();
    let mut one = a.clone();
    one.split = part_split;
    one.having = None;
    let mut sort_est_iter = sort_ests.into_iter();
    for (child, est) in std::mem::take(&mut append.children).into_iter().zip(&parts) {
        let mut one = one.clone();
        one.expected_groups = vec![est.rows];
        let child = match &proj_shell {
            Some(proj) => {
                let mut projected = proj.clone();
                projected.est = Estimate { rows: child.est.rows, startup_cost: child.est.startup_cost, total_cost: child.est.total_cost, width: projected.est.width };
                if let NodeKind::Project(p) = &mut projected.kind {
                    p.input = child;
                }
                projected
            }
            None => child,
        };
        one.input = match &shell {
            Some(shell) => {
                let mut sorted = shell.clone();
                let sort_est = sort_est_iter.next().unwrap_or(child.est);
                sorted.est = Estimate { rows: child.est.rows, startup_cost: sort_est.startup_cost, total_cost: sort_est.total_cost, width: sorted.est.width };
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
    append.prune = None;
    append.merge = merge;
    let mut joined = st.new_node(NodeKind::Append(append), node.out.clone());
    joined.vars = node.vars.clone();
    joined.ordering = node.ordering.clone();
    joined.est = together;
    combine.split = final_split;
    combine.input = joined;
    node.kind = NodeKind::Aggregate(combine);
    node.est = Estimate { startup_cost: finish.startup, total_cost: finish.total, ..node.est };
    Ok(node)
}
