//! `enable_partitionwise_aggregate` (PG `create_partitionwise_grouping_paths`). Where the grouping keys include the
//! partition key, so that every group has its rows in one partition, each partition is aggregated by itself and the
//! results are appended, level by level of a partitioned partition (`PARTITIONWISE_AGGREGATE_FULL`). Otherwise each
//! partition is aggregated as far as transition states, the results are appended, and a final step combines the states
//! (`PARTITIONWISE_AGGREGATE_PARTIAL`).

use pgarbor_catalog::partition::{keeps_byte_order, key_items};
use pgarbor_common::{Oid, Result};
use pgarbor_sql::ir::{BoundExpr, ExprKind};

use crate::context::PlannerState;
use crate::cost;
use crate::inherit::Member;
use crate::logical::{LogicalNode, LogicalPlan};
use crate::paths::Path;
use crate::plan::{AggSplit, AggStrategy, AggregateNode, AppendNode, Estimate, NodeKind, PlanNode, SortKeySpec, SortNode};
use crate::scan_cost::Cost;

#[path = "partition_agg_split.rs"]
mod partition_agg_split;

use partition_agg_split::{partitions, sort_cost, split, step, take_append};
pub(crate) use partition_agg_split::{
    can_split_logical, estimate_hash_sort_split, estimate_hash_split, key_is_non_nullable_partition_key,
    key_is_partition_key,
};

fn empty() -> PlanNode {
    PlanNode::new(NodeKind::Append(AppendNode::default()), Vec::new())
}

/// How a partitioned scan, or a join that is done partition by partition, divides its rows.
#[derive(Clone, Debug, Default)]
pub(crate) struct PartNode {
    /// What all rows of one part agree on. `None` where no grouping tells the parts apart.
    pub key: Option<Vec<BoundExpr>>,
    /// The partitions of a table scan. None for a join, whose parts are the children of its Append.
    parts: Vec<PartNode>,
    /// The table of a partition with rows of its own.
    table: Oid,
}

impl PartNode {
    /// A join whose parts agree on `key`.
    pub(crate) fn join(key: Option<Vec<BoundExpr>>) -> PartNode {
        PartNode { key, ..PartNode::default() }
    }

    /// Every level of partitions is told apart by `keys`.
    fn all_covered(&self, st: &PlannerState, keys: &[BoundExpr]) -> bool {
        covers(st, keys, self) && self.parts.iter().all(|p| p.parts.is_empty() || p.all_covered(st, keys))
    }
}

/// Note how the scan `rt` of the partitioned table `root` divides its rows among `members`.
pub(crate) fn note_scan(st: &mut PlannerState, level: u32, rt: u32, root: Oid, members: &[Member]) -> Result<()> {
    // A table of an older build, placed in byte order, is not aggregated partition by partition, not even in
    // part (amendment `catalog-partition-collation-order`).
    let snap = st.ctx.env.snapshot().clone();
    if snap.relation(root).is_some_and(|rel| keeps_byte_order(st.ctx.env, rel)) {
        return Ok(());
    }
    let node = part_node(st, rt, root, root, members)?;
    st.partitioned_scans.insert((level, rt), node);
    Ok(())
}

/// The division of `table`, a member of the tree of `root`, with its key in terms of the columns of `root`.
fn part_node(st: &mut PlannerState, rt: u32, root: Oid, table: Oid, members: &[Member]) -> Result<PartNode> {
    let snap = st.ctx.env.snapshot().clone();
    let mut parts = Vec::with_capacity(members.len());
    for m in members {
        if !snap.is_partitioned(m.table) {
            parts.push(PartNode { table: m.table, ..PartNode::default() });
        } else if !m.parts.is_empty() {
            pgarbor_common::stack::check()?;
            parts.push(part_node(st, rt, root, m.table, &m.parts)?);
        }
    }
    Ok(PartNode { key: root_key(st, rt, root, table)?, parts, table })
}

fn root_key(st: &mut PlannerState, rt: u32, root: Oid, table: Oid) -> Result<Option<Vec<BoundExpr>>> {
    let snap = st.ctx.env.snapshot().clone();
    let (Some(rel), Some(of_root)) = (snap.relation(table), snap.relation(root)) else { return Ok(None) };
    let Some(key) = &rel.partition_key else { return Ok(None) };
    let items = key_items(st.ctx.env, rel);
    if items.len() != key.columns.len() {
        return Ok(None);
    }
    let mut stored = key.exprs.iter();
    let mut exprs = Vec::with_capacity(key.columns.len());
    for (attnum, item) in key.columns.iter().zip(&items) {
        let expr = match *attnum {
            // An expression of a partition below is written in the columns of that partition.
            0 if table == root => match stored.next() {
                Some(e) => crate::bitmap::key_expr(st, e, table, rt)?,
                None => None,
            },
            0 => None,
            a => rel
                .columns
                .iter()
                .find(|c| c.attnum == a)
                .and_then(|c| of_root.column_by_name(&c.name))
                .map(|c| BoundExpr::column(0, rt, c.attnum, c.type_id)),
        };
        let Some(expr) = expr else { return Ok(None) };
        // With the collation that decides the partition of a row.
        exprs.push(expr.collated(item.collation));
    }
    Ok(Some(exprs))
}

/// Whether the grouping keys include the key of `node`, under collations that call the same values equal (PG
/// `group_by_has_partkey`).
fn covers(st: &PlannerState, keys: &[BoundExpr], node: &PartNode) -> bool {
    fn collation_of(e: &BoundExpr) -> Oid {
        match &e.kind {
            ExprKind::Collate(c) if c.collation != 0 => c.collation,
            ExprKind::Cast(cast) if cast.plan.is_noop() => {
                if e.collation != 0 { e.collation } else { collation_of(&cast.arg) }
            }
            _ => e.collation,
        }
    }
    let matches = |g: &BoundExpr, k: &BoundExpr| {
        crate::partitionwise::same(crate::optimizer::relnode::bare(g), crate::optimizer::relnode::bare(k))
            && crate::join::collations_agree(st, collation_of(k), collation_of(g))
    };
    node.key.as_ref().is_some_and(|key| key.iter().all(|k| keys.iter().any(|g| matches(g, k))))
}

/// The partitioned relation that the Append below the aggregate reads, if it reads one.
fn divided<'s>(st: &'s PlannerState, level: u32, keys: &[BoundExpr], append: &AppendNode) -> Option<&'s PartNode> {
    let mut found = None;
    for rt in &append.rels {
        if let Some(node) = st.partitioned_scans.get(&(level, *rt)) {
            if covers(st, keys, node) {
                return Some(node);
            }
            found = Some(node);
        }
    }
    found
}

/// The table that a child of the Append reads.
fn table_of(node: &PlanNode) -> Option<Oid> {
    match &node.kind {
        NodeKind::SeqScan(s) => Some(s.table.oid),
        NodeKind::IndexScan(s) => Some(s.table.oid),
        NodeKind::BitmapHeapScan(s) => Some(s.table.oid),
        _ => node.children().first().and_then(|c| table_of(c)),
    }
}

/// `node`, an aggregate, done partition by partition if its input is divided into partitions and
/// `enable_partitionwise_aggregate` allows it.
pub(crate) fn by_partition(
    st: &mut PlannerState,
    level: u32,
    node: PlanNode,
    merge_ordered: bool,
    part_key_grouped: bool,
) -> Result<PlanNode> {
    if !st.ctx.options.enable_partitionwise_aggregate {
        return Ok(node);
    }
    let NodeKind::Aggregate(a) = &node.kind else { return Ok(node) };
    if a.grouping_sets.is_some() {
        return Ok(node);
    }
    let Some((append, _)) = partitions(a) else { return Ok(node) };
    let Some(tree) = divided(st, level, &a.group_keys, append) else { return Ok(node) };
    // A sub-query belongs to one node of the plan.
    let sub_query = |e: &BoundExpr| e.any(&mut |x| matches!(x.kind, ExprKind::SubPlan(_)));
    let shareable = !a.aggs.iter().flat_map(|c| &c.args).chain(&a.having).any(sub_query);
    if shareable && !a.group_keys.is_empty() && covers(st, &a.group_keys, tree) {
        let tree = tree.clone();
        return full(st, node, &tree, merge_ordered);
    }
    split(st, node, merge_ordered, part_key_grouped)
}

/// Whether `keys` covers every level of a partitioned base relation read by `lp`.
pub(crate) fn is_all_covered(st: &PlannerState, lp: &LogicalPlan, keys: &[BoundExpr]) -> bool {
    if keys.is_empty() {
        return false;
    }
    match &lp.node {
        LogicalNode::Scan(scan) => st
            .partitioned_scans
            .get(&(lp.level, scan.rt_index))
            .is_some_and(|tree| tree.all_covered(st, keys)),
        LogicalNode::Filter(f) => is_all_covered(st, &f.input, keys),
        LogicalNode::Project(p) => is_all_covered(st, &p.input, keys),
        _ => false,
    }
}

/// Shape and cost inputs for [`estimate_full_parallel_append`].
pub(crate) struct ParallelAppendEstimate {
    pub(crate) groups: f64,
    pub(crate) output_rows: f64,
    pub(crate) keys: usize,
    pub(crate) work: f64,
    pub(crate) width: f64,
    pub(crate) workers: u32,
}

/// Estimate `Gather Merge -> Sort -> Parallel Append -> [HashAggregate -> Seq Scan]` over leaf `parts`
/// when `enable_partitionwise_aggregate` is on and all partition levels are covered.
pub(crate) fn estimate_full_parallel_append(
    st: &PlannerState,
    parts: &[std::rc::Rc<Path>],
    est: ParallelAppendEstimate,
) -> Cost {
    let ParallelAppendEstimate { groups, output_rows, keys, work, width, workers } = est;
    let total_rows: f64 = parts.iter().map(|p| p.rows.max(1.0)).sum::<f64>().max(1.0);
    let mut max_child = 0.0_f64;
    let mut sum_child = 0.0_f64;
    for p in parts {
        let rows = p.rows.max(1.0);
        let share = rows / total_rows;
        let part_groups = (groups * share).ceil().max(1.0).min(rows);
        let c = Cost { startup: p.cost.startup, total: p.cost.total }.hashed(rows, part_groups, keys, work);
        max_child = max_child.max(c.total);
        sum_child += c.total;
    }
    let p = &st.ctx.options.parallel;
    let mut divisor = f64::from(workers.max(1));
    if p.leader_participation {
        divisor += (1.0 - 0.3 * divisor).max(0.0);
    }
    let pa_total = max_child.max(sum_child / divisor.max(1.0));
    let sort_rows = output_rows.max(1.0);
    let sort_cost = Cost { startup: pa_total, total: pa_total }.sorted(crate::scan_cost::SortSize {
        rows: sort_rows,
        width,
        kept: None,
        memory: st.ctx.options.work_mem,
    });
    let merge_cost = sort_rows * 0.005 * f64::from(workers + 1).log2().max(1.0);
    Cost {
        startup: sort_cost.startup + p.setup_cost,
        total: sort_cost.total + merge_cost + p.setup_cost + p.tuple_cost * 1.05 * sort_rows,
    }
}

/// Options for [`split_partial`].
pub(crate) struct SplitPartialSpec<'a> {
    pub(crate) level: u32,
    pub(crate) workers: u32,
    pub(crate) merge: &'a [SortKeySpec],
    pub(crate) combine_template: &'a AggregateNode,
    pub(crate) having: Option<BoundExpr>,
    pub(crate) append_aware: bool,
}

/// Rewrite a native `Partial HashAggregate` over a partitioned `Append` (inside `Gather Merge`)
/// into per-partition `Finalize GroupAggregate -> Gather Merge -> Sort -> Partial HashAggregate -> [Append]`
/// wrapped in `Append` when `group_keys` matches level 1 (but not all sub-partition levels) and
/// `parallel_setup_cost == 0` (PG 18.7 `partition_aggregate:1207`). Keeping `Partial HashAggregate`
/// directly below `Sort` / `Gather Merge` lets `setrefs.rs` restore `Finalize`'s keys/aggs and `gather.merge`;
/// `parallel::push_partial_agg_into_append` then pushes `Partial HashAggregate` below `Append`
/// (covering `1207` sub-partitions as well as `1281`, `1387`, and `1424`).
pub(crate) fn split_partial(
    st: &mut PlannerState,
    partial: PlanNode,
    spec: SplitPartialSpec<'_>,
) -> Result<Option<PlanNode>> {
    let SplitPartialSpec { level, workers, merge, combine_template, having, append_aware } = spec;
    if !st.ctx.options.enable_partitionwise_aggregate {
        return Ok(None);
    }
    let NodeKind::Aggregate(a) = &partial.kind else { return Ok(None) };
    if a.split != AggSplit::Partial || a.strategy != AggStrategy::Hashed || a.group_keys.is_empty() || a.grouping_sets.is_some() {
        return Ok(None);
    }
    let sub_query = |e: &BoundExpr| e.any(&mut |x| matches!(x.kind, ExprKind::SubPlan(_)));
    if a.aggs.iter().flat_map(|c| c.args.iter().chain(c.filter.iter())).chain(&a.group_keys).chain(&having).any(sub_query) {
        return Ok(None);
    }
    let Some((append_ref, sort_ref)) = partitions(a) else { return Ok(None) };
    if sort_ref.is_some() || append_ref.children.len() < 2 || append_ref.prune.is_some() || !append_ref.merge.is_empty() {
        return Ok(None);
    }
    let p = &st.ctx.options.parallel;
    let Some(tree) = divided(st, level, &a.group_keys, append_ref).cloned() else { return Ok(None) };
    let per_level1 = !merge.is_empty()
        && p.setup_cost == 0.0
        && covers(st, &a.group_keys, &tree)
        && tree.parts.iter().any(|sub| !sub.parts.is_empty() && !sub.all_covered(st, &a.group_keys));
    if !per_level1 {
        return Ok(None);
    }
    let mut partial = partial;
    let NodeKind::Aggregate(a_mut) = &mut partial.kind else { return Ok(None) };
    let (mut append, _sort_shell, proj_shell) = take_append(a_mut)?;
    let partial_template = a_mut.clone();
    let total_rows: f64 = append.children.iter().map(|c| c.est.rows.max(1.0)).sum::<f64>().max(1.0);
    let groups = combine_template.expected_groups.iter().sum::<f64>().max(1.0);
    let mut divisor = f64::from(workers.max(1));
    if p.leader_participation {
        divisor += (1.0 - 0.3 * divisor).max(0.0);
    }
    let divisor = divisor.max(1.0);
    let keys = partial_template.group_keys.len();
    let work = partial_template.aggs.len() as f64;
    let width = partial.est.width;

    let mut remaining = std::mem::take(&mut append.children);
    let mut branches = Vec::with_capacity(tree.parts.len());
    let mut branch_ests = Vec::with_capacity(tree.parts.len());
    for part in &tree.parts {
        let mut leaves = Vec::new();
        let mut waiting = vec![part];
        while let Some(next) = waiting.pop() {
            waiting.extend(next.parts.iter().rev());
            if next.parts.is_empty()
                && let Some(at) = remaining.iter().position(|s| table_of(s) == Some(next.table)) {
                    leaves.push(remaining.remove(at));
                }
        }
        if leaves.is_empty() {
            continue;
        }
        let leaf_rows: f64 = leaves.iter().map(|l| l.est.rows.max(1.0)).sum();
        let share = (leaf_rows / total_rows).min(1.0);
        let branch_groups = (groups * share).ceil().max(1.0);
        let raw_input = if leaves.len() == 1 {
            let Some(only) = leaves.pop() else { continue };
            only
        } else {
            let ests: Vec<Estimate> = leaves.iter().map(|c| c.est).collect();
            let max_c = ests.iter().map(|e| e.total_cost).fold(0.0_f64, f64::max);
            let sum_c: f64 = ests.iter().map(|e| e.total_cost).sum();
            let pa_rows: f64 = ests.iter().map(|e| e.rows).sum();
            let (leaf_out, leaf_vars) = leaves
                .first()
                .map(|l| (l.out.clone(), l.vars.clone()))
                .unwrap_or_else(|| (Vec::new(), Vec::new()));
            let leaf_width = ests.first().map_or(width, |e| e.width);
            let mut sub_app = st.new_node(
                NodeKind::Append(AppendNode {
                    children: leaves,
                    merge: Vec::new(),
                    rels: Vec::new(),
                    prune: None,
                    removed: 0,
                    partitionwise: false,
                }),
                leaf_out,
            );
            sub_app.vars = leaf_vars;
            sub_app.ordering = Vec::new();
            sub_app.level = partial.level;
            sub_app.est = Estimate {
                startup_cost: ests.iter().map(|e| e.startup_cost).fold(f64::INFINITY, f64::min).min(max_c),
                total_cost: max_c.max(sum_c / divisor),
                rows: pa_rows,
                width: leaf_width,
            };
            sub_app
        };
        let input = match &proj_shell {
            Some(proj) => {
                let mut projected = proj.clone();
                projected.est = Estimate {
                    rows: raw_input.est.rows,
                    startup_cost: raw_input.est.startup_cost,
                    total_cost: raw_input.est.total_cost,
                    width: projected.est.width,
                };
                if let NodeKind::Project(pr) = &mut projected.kind {
                    pr.input = raw_input;
                }
                projected
            }
            None => raw_input,
        };
        let p_in_est = input.est;
        let pg = branch_groups.min(p_in_est.rows.max(1.0));
        let p_cost = step(&p_in_est, AggStrategy::Hashed, p_in_est.rows.max(1.0), pg, keys, work);
        let mut one = partial_template.clone();
        one.expected_groups = vec![pg];
        one.having = None;
        one.input = input;
        let mut branch_partial = st.new_node(NodeKind::Aggregate(one), partial.out.clone());
        branch_partial.vars = partial.vars.clone();
        branch_partial.ordering = Vec::new();
        branch_partial.level = partial.level;
        let p_est = Estimate { startup_cost: p_cost.startup, total_cost: p_cost.total, rows: pg, width };
        branch_partial.est = p_est;

        let total_groups = (p_est.rows * divisor).max(1.0);
        let gm_cost = Cost { startup: p_est.total_cost, total: p_est.total_cost }.sorted(crate::scan_cost::SortSize {
            rows: p_est.rows.max(1.0),
            width: f64::from(width),
            kept: None,
            memory: st.ctx.options.work_mem,
        });
        let gm_total = gm_cost.total + p.setup_cost + p.tuple_cost * total_groups;
        let gather_input = if !merge.is_empty() {
            let mut sort_node = st.new_node(
                NodeKind::Sort(Box::new(SortNode {
                    input: branch_partial,
                    keys: merge.to_vec(),
                    limit: None,
                    presorted: 0,
                })),
                partial.out.clone(),
            );
            sort_node.vars = partial.vars.clone();
            sort_node.ordering = merge.to_vec();
            sort_node.level = partial.level;
            sort_node.est = Estimate {
                startup_cost: gm_cost.startup,
                total_cost: gm_cost.total,
                rows: p_est.rows,
                width,
            };
            sort_node
        } else {
            branch_partial
        };
        let mut gathered = st.new_node(
            NodeKind::Gather(Box::new(crate::plan::GatherNode {
                input: gather_input,
                workers,
                single_copy: false,
                merge: merge.to_vec(),
                hidden: false,
                serial: Vec::new(),
                append_aware,
            })),
            partial.out.clone(),
        );
        gathered.vars = partial.vars.clone();
        gathered.ordering = merge.to_vec();
        gathered.level = partial.level;
        gathered.est = Estimate {
            startup_cost: gm_cost.startup + p.setup_cost,
            total_cost: gm_total,
            rows: total_groups,
            width,
        };
        gathered.props = vec![crate::plan::Prop {
            key: "Workers Planned".to_string(),
            value: crate::plan::PropValue::Int(i64::from(workers)),
        }];
        let f_cost = step(&gathered.est, AggStrategy::Sorted, total_groups, branch_groups, keys, work);
        let mut fin = combine_template.clone();
        fin.split = AggSplit::Final;
        fin.strategy = AggStrategy::Sorted;
        fin.input = gathered;
        fin.expected_groups = vec![branch_groups];
        fin.having.clone_from(&having);
        let mut fin_node = st.new_node(NodeKind::Aggregate(Box::new(fin)), partial.out.clone());
        fin_node.vars = partial.vars.clone();
        fin_node.ordering = merge.to_vec();
        fin_node.level = partial.level;
        fin_node.est = Estimate {
            startup_cost: f_cost.startup,
            total_cost: f_cost.total,
            rows: branch_groups,
            width,
        };
        branch_ests.push(fin_node.est);
        branches.push(fin_node);
    }
    if !remaining.is_empty() || branches.len() < 2 {
        return Ok(None);
    }
    let rows: f64 = branch_ests.iter().map(|e| e.rows).sum();
    let mut top = st.new_node(
        NodeKind::Append(AppendNode {
            children: branches,
            merge: Vec::new(),
            rels: Vec::new(),
            prune: None,
            removed: 0,
            partitionwise: true,
        }),
        partial.out.clone(),
    );
    top.vars = partial.vars.clone();
    top.ordering = Vec::new();
    top.level = partial.level;
    top.est = cost::cost_node("append", rows, width, &branch_ests)?;
    Ok(Some(top))
}

/// An Append of one aggregate for each partition of `tree`.
fn full(st: &mut PlannerState, mut node: PlanNode, tree: &PartNode, merge_ordered: bool) -> Result<PlanNode> {
    let NodeKind::Aggregate(a) = &mut node.kind else { return Ok(node) };
    let sorted = matches!(a.strategy, AggStrategy::Sorted);
    let mut aggregate = a.clone();
    let (mut append, sort, project) = take_append(a)?;
    // The groups of different partitions are apart: in order only where the children are merged.
    let merge = match &sort {
        _ if !sorted => Vec::new(),
        Some(PlanNode { kind: NodeKind::Sort(s), .. }) => s.keys.clone(),
        _ => std::mem::take(&mut append.merge),
    };
    // This Append has the groups of the parts, not the rows of the table: the table itself takes no name in EXPLAIN.
    // Nor is it pruned when the query runs (PG prunes only the Append of a table or join).
    append.rels.clear();
    append.prune = None;
    // The input of the aggregates may be sorted further, for an aggregate with ORDER BY or DISTINCT. Keep
    // `append.merge` when the parent consumes the grouping order; otherwise emit plain `Append` (as PG does when a
    // parent `Sort` re-sorts on additional keys or no ordering is needed). Sub-partitions that aggregate across
    // children still keep `shell.merge`.
    let sub_merge: Vec<SortKeySpec> = merge.iter().take_while(|k| aggregate.group_keys.contains(&k.expr)).cloned().collect();
    if merge_ordered {
        append.merge.clone_from(&sub_merge);
    } else {
        append.merge.clear();
    }
    let total_rows: f64 = append.children.iter().map(|c| c.est.rows.max(1.0)).sum::<f64>().max(1.0);
    let total_groups = aggregate.expected_groups.iter().sum::<f64>().max(1.0);
    let share = 1.0 / append.children.len().max(1) as f64;
    aggregate.expected_groups.iter_mut().for_each(|g| *g = (*g * share).max(1.0));
    let mut children = std::mem::take(&mut append.children);
    let mut ests = Vec::with_capacity(children.len());
    let shell = Template {
        aggregate,
        sort,
        project,
        node: node.clone_without_children(NodeKind::Append(AppendNode::default())),
        total_rows,
        total_groups,
        merge: sub_merge,
    };
    if tree.parts.iter().any(|p| !p.parts.is_empty() && !p.all_covered(st, &shell.aggregate.group_keys)) {
        for part in &tree.parts {
            shell.part(st, part, &mut children, &mut append.children, &mut ests)?;
        }
    }
    // What no partition of the tree claims: the parts of a join, or all children where every level is covered.
    for child in children {
        let one = shell.over(st, child, &mut ests);
        append.children.push(one);
    }
    let rows = ests.iter().map(|e| e.rows).sum();
    node.est = cost::cost_node("append", rows, node.est.width, &ests)?;
    node.kind = NodeKind::Append(AppendNode { partitionwise: true, ..append });
    node.ordering = Vec::new();
    Ok(node)
}

/// What the aggregate of each partition is made from.
struct Template {
    aggregate: Box<AggregateNode>,
    sort: Option<PlanNode>,
    project: Option<PlanNode>,
    node: PlanNode,
    total_rows: f64,
    total_groups: f64,
    merge: Vec<SortKeySpec>,
}

impl Template {
    fn projected(&self, child: PlanNode) -> PlanNode {
        let Some(shell) = &self.project else { return child };
        let mut proj = shell.clone();
        proj.est = Estimate { rows: child.est.rows, startup_cost: child.est.startup_cost, total_cost: child.est.total_cost, width: proj.est.width };
        if let NodeKind::Project(p) = &mut proj.kind {
            p.input = child;
        }
        proj
    }

    fn sorted(&self, child: PlanNode) -> PlanNode {
        let child = self.projected(child);
        let Some(shell) = &self.sort else { return child };
        let mut sorted = shell.clone();
        let s = sort_cost(child.est.rows);
        let startup = child.est.total_cost + s.startup;
        sorted.est = Estimate {
            rows: child.est.rows,
            startup_cost: startup,
            total_cost: child.est.total_cost + s.total,
            width: sorted.est.width,
        };
        if let NodeKind::Sort(sn) = &mut sorted.kind {
            sn.input = child;
        }
        sorted
    }

    fn part_est(&self, input: &Estimate, leaf_rows: f64) -> Estimate {
        let share = (leaf_rows / self.total_rows).min(1.0);
        let groups = (self.total_groups * share).ceil().max(1.0).min(input.rows.max(1.0));
        let cost = step(
            input,
            self.aggregate.strategy,
            input.rows.max(1.0),
            groups,
            self.aggregate.group_keys.len(),
            self.aggregate.aggs.len() as f64,
        );
        Estimate {
            rows: (self.node.est.rows * share).max(1.0),
            startup_cost: cost.startup,
            total_cost: cost.total,
            width: self.node.est.width,
        }
    }

    fn aggregate_over(&self, st: &mut PlannerState, input: PlanNode, est: Estimate) -> PlanNode {
        let mut one = self.aggregate.clone();
        one.input = input;
        let mut part = st.new_node(NodeKind::Aggregate(one), self.node.out.clone());
        part.vars = self.node.vars.clone();
        part.ordering = self.node.ordering.clone();
        part.est = est;
        part
    }

    fn over(&self, st: &mut PlannerState, child: PlanNode, ests: &mut Vec<Estimate>) -> PlanNode {
        let leaf_rows = child.est.rows.max(1.0);
        let input = self.sorted(child);
        let est = self.part_est(&input.est, leaf_rows);
        ests.push(est);
        self.aggregate_over(st, input, est)
    }

    /// The aggregates of `part`, taking its scans out of `scans`.
    fn part(&self, st: &mut PlannerState, part: &PartNode, scans: &mut Vec<PlanNode>, out: &mut Vec<PlanNode>, ests: &mut Vec<Estimate>) -> Result<()> {
        pgarbor_common::stack::check()?;
        if part.parts.is_empty() {
            if let Some(at) = scans.iter().position(|s| table_of(s) == Some(part.table)) {
                let child = scans.remove(at);
                out.push(self.over(st, child, ests));
            }
            return Ok(());
        }
        if covers(st, &self.aggregate.group_keys, part) {
            return part.parts.iter().try_for_each(|p| self.part(st, p, scans, out, ests));
        }
        // Groups span the partitions below this one: they are aggregated together.
        let mut leaves = Vec::new();
        let mut waiting: Vec<&PartNode> = vec![part];
        while let Some(next) = waiting.pop() {
            waiting.extend(next.parts.iter().rev());
            if next.parts.is_empty()
                && let Some(at) = scans.iter().position(|s| table_of(s) == Some(next.table)) {
                    leaves.push(scans.remove(at));
                }
        }
        match leaves.len() {
            0 => Ok(()),
            1 => {
                out.extend(leaves.pop().map(|child| self.over(st, child, ests)));
                Ok(())
            }
            _ => {
                let inputs: Vec<Estimate> = leaves.iter().map(|l| l.est).collect();
                let rows = inputs.iter().map(|e| e.rows).sum();
                let together = cost::cost_node("append", rows, inputs.first().map_or(0, |e| e.width), &inputs)?;
                let mut below = st.new_node(NodeKind::Append(AppendNode::default()), leaves.first().map_or_else(Vec::new, |l| l.out.clone()));
                below.vars = leaves.first().map_or_else(Vec::new, |l| l.vars.clone());
                below.est = together;
                if let NodeKind::Append(append) = &mut below.kind {
                    append.children = leaves;
                    // Children that come in order are merged, not sorted again.
                    if self.sort.is_none() {
                        append.merge.clone_from(&self.merge);
                    }
                }
                let input = self.sorted(below);
                let est = self.part_est(&input.est, rows.max(1.0));
                ests.push(est);
                let whole = self.aggregate_over(st, input, est);
                out.push(split(st, whole, false, false)?);
                Ok(())
            }
        }
    }
}

#[cfg(test)]
#[path = "partition_agg_tests.rs"]
mod tests;
