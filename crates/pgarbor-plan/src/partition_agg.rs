//! `enable_partitionwise_aggregate` (PG `create_partitionwise_grouping_paths`). Where the grouping keys include the
//! partition key, so that every group has its rows in one partition, each partition is aggregated by itself and the
//! results are appended, level by level of a partitioned partition (`PARTITIONWISE_AGGREGATE_FULL`). Otherwise each
//! partition is aggregated as far as transition states, the results are appended, and a final step combines the states
//! (`PARTITIONWISE_AGGREGATE_PARTIAL`).
use pgarbor_catalog::partition::{keeps_byte_order, key_items};
use pgarbor_common::{Oid, PgError, Result};
use pgarbor_sql::ir::{BoundExpr, ExprKind};
use pgarbor_types::{compare, oids};

use crate::context::PlannerState;
use crate::cost;
use crate::inherit::Member;
use crate::logical::{LogicalAggregate, LogicalNode, LogicalPlan, ScanSource};
use crate::paths::Path;
use crate::plan::{AggSplit, AggStrategy, AggregateNode, AppendNode, Estimate, NodeKind, PlanNode, SortKeySpec, SortNode};
use crate::scan_cost::Cost;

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

    /// Whether this partition tree contains leaf table `oid`.
    fn contains_table(&self, oid: Oid) -> bool {
        self.table == oid || self.parts.iter().any(|p| p.contains_table(oid))
    }
}

/// Whether `group_key_props` (from EXPLAIN annotation after `setrefs`) covers the top-level
/// partition key columns of the partitioned table owning `leaf_oid` (`patype == FULL`), matching
/// PG 18.7 `planner.c:7604, 8382` for `parallel::push_partial_agg_into_append`.
pub(crate) fn is_full_partkey_grouping_prop(
    st: &PlannerState,
    leaf_oid: Oid,
    group_key_props: &[crate::plan::Prop],
) -> bool {
    let Some(tree) = st.partitioned_scans.values().find(|t| t.table != 0 && t.contains_table(leaf_oid)) else {
        return false;
    };
    let snap = st.ctx.env.snapshot();
    let Some(rel) = snap.relation(tree.table) else { return false };
    let Some(pk) = &rel.partition_key else { return false };
    if pk.columns.is_empty() || pk.columns.iter().any(|&a| a <= 0) {
        return false;
    }
    let key_names: Vec<&str> = pk
        .columns
        .iter()
        .filter_map(|&a| rel.columns.iter().find(|c| c.attnum == a).map(|c| c.name.as_str()))
        .collect();
    if key_names.len() != pk.columns.len() {
        return false;
    }
    let Some(gk) = group_key_props.iter().find(|p| p.key == "Group Key") else { return false };
    let items: Vec<&str> = match &gk.value {
        crate::plan::PropValue::List(list) => list.iter().map(String::as_str).collect(),
        crate::plan::PropValue::Text(s) => vec![s.as_str()],
        _ => return false,
    };
    fn bare_col(s: &str) -> &str {
        let s = s.trim();
        let s = s.strip_prefix('(').and_then(|x| x.strip_suffix(')')).unwrap_or(s).trim();
        s.rsplit('.').next().unwrap_or(s).trim()
    }
    key_names.iter().all(|name| items.iter().any(|item| bare_col(item) == *name))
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

/// Estimate `Gather Merge -> Sort -> Parallel Append -> [HashAggregate -> Seq Scan]` over leaf `parts`
/// when `enable_partitionwise_aggregate` is on and all partition levels are covered.
pub(crate) fn estimate_full_parallel_append(
    st: &PlannerState,
    parts: &[std::rc::Rc<Path>],
    groups: f64,
    output_rows: f64,
    keys: usize,
    work: f64,
    width: f64,
    workers: u32,
) -> Cost {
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

/// Rewrite a native `Partial HashAggregate` over a partitioned `Append` (inside `Gather Merge`)
/// into per-partition `Finalize GroupAggregate -> Gather Merge -> Sort -> Partial HashAggregate -> [Append]`
/// wrapped in `Append` when `group_keys` matches level 1 (but not all sub-partition levels) and
/// `parallel_setup_cost == 0` (PG 18.7 `partition_aggregate:1207`). Keeping `Partial HashAggregate`
/// directly below `Sort` / `Gather Merge` lets `setrefs.rs` restore `Finalize`'s keys/aggs and `gather.merge`;
/// `parallel::push_partial_agg_into_append` then pushes `Partial HashAggregate` below `Append`
/// (covering `1207` sub-partitions as well as `1281`, `1387`, and `1424`).
pub(crate) fn split_partial(
    st: &mut PlannerState,
    level: u32,
    partial: PlanNode,
    workers: u32,
    merge: &[SortKeySpec],
    combine_template: &AggregateNode,
    having: Option<BoundExpr>,
    append_aware: bool,
) -> Result<Option<PlanNode>> {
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
fn take_append(a: &mut AggregateNode) -> Result<(AppendNode, Option<PlanNode>, Option<PlanNode>)> {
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
fn partitions(a: &AggregateNode) -> Option<(&AppendNode, Option<&Vec<SortKeySpec>>)> {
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

fn step(input: &Estimate, strategy: AggStrategy, rows: f64, groups: f64, keys: usize, work: f64) -> Cost {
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

fn sort_cost(rows: f64) -> Cost {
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
fn split(st: &mut PlannerState, mut node: PlanNode, merge_ordered: bool, part_key_grouped: bool) -> Result<PlanNode> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{PlanContext, PlanOptions};
    use crate::plan::{OutCol, ProjectNode, ResultNode, SortNode};
    use pgarbor_catalog::testing;
    use pgarbor_types::TypeId;

    #[test]
    fn template_costs_follow_leaf_rows_and_full_parallel_append_uses_max_child() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let mut opts = PlanOptions::default();
        opts.parallel.workers_per_gather = 2;
        opts.parallel.setup_cost = 0.0;
        let ctx = PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: opts,
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let mut st = PlannerState::new(&ctx);
        fn mk_leaf(rows: f64, total: f64) -> PlanNode {
            let mut n = PlanNode::new(
                NodeKind::Result(ResultNode { exprs: Vec::new(), one_time_filter: None, unscanned: Vec::new() }),
                vec![OutCol { name: "a".into(), ty: TypeId::INT4 }],
            );
            n.est = Estimate { startup_cost: 0.0, total_cost: total, rows, width: 13 };
            n
        }
        let key = SortKeySpec {
            expr: BoundExpr::column(0, 1, 1, TypeId::INT4),
            descending: false,
            nulls_first: false,
            collation: 0,
            using_op: None,
        };
        let sort_shell = PlanNode::new(
            NodeKind::Sort(Box::new(SortNode {
                input: mk_leaf(1.0, 0.0),
                keys: vec![key],
                limit: None,
                presorted: 0,
            })),
            vec![OutCol { name: "a".into(), ty: TypeId::INT4 }],
        );
        let agg = Box::new(AggregateNode {
            strategy: AggStrategy::Sorted,
            input: mk_leaf(1.0, 0.0),
            group_keys: vec![BoundExpr::column(0, 1, 1, TypeId::INT4)],
            aggs: Vec::new(),
            grouping_sets: None,
            expected_groups: vec![10.0],
            having: None,
            split: AggSplit::Simple,
            rollups: Vec::new(),
            dependent: Vec::new(),
            key_order: Vec::new(),
        });
        let mut base = PlanNode::new(NodeKind::Append(AppendNode::default()), vec![OutCol { name: "a".into(), ty: TypeId::INT4 }]);
        base.est = Estimate { startup_cost: 0.0, total_cost: 1000.0, rows: 30.0, width: 13 };
        let tpl = Template {
            aggregate: agg,
            sort: Some(sort_shell),
            project: Some(PlanNode::new(NodeKind::Project(Box::new(ProjectNode::new(mk_leaf(1.0, 0.0), Vec::new()))), Vec::new())),
            node: base,
            total_rows: 30_000.0,
            total_groups: 30.0,
            merge: Vec::new(),
        };
        let mut ests = Vec::new();
        let p1 = tpl.over(&mut st, mk_leaf(12_000.0, 185.0), &mut ests);
        let p3 = tpl.over(&mut st, mk_leaf(10_000.0, 205.0), &mut ests);
        let p2 = tpl.over(&mut st, mk_leaf(8_000.0, 164.0), &mut ests);
        assert!(p1.est.startup_cost > p3.est.startup_cost && p3.est.startup_cost > p2.est.startup_cost);
        assert!(p1.est.total_cost > p3.est.total_cost && p3.est.total_cost > p2.est.total_cost);

        let parts: Vec<std::rc::Rc<Path>> = [(12_000.0, 185.0), (7_000.0, 108.0), (6_000.0, 93.0), (3_000.0, 47.0), (2_000.0, 31.0)]
            .into_iter()
            .map(|(rows, total)| std::rc::Rc::new(Path::new(&st, Cost { startup: 0.0, total }, rows, 13.0, move |_| Ok(mk_leaf(rows, total)))))
            .collect();
        let pw_cost = estimate_full_parallel_append(&st, &parts, 1200.0, 400.0, 3, 2.0, 29.0, 2);
        assert!(pw_cost.total < 900.0, "expected parallel append cost below serial sum, got {pw_cost:?}");
        Ok(())
    }

    #[test]
    fn split_group_without_aggs_matches_pg187_cost_group_and_merge_append() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let ctx = PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: PlanOptions { enable_partitionwise_aggregate: true, ..PlanOptions::default() },
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let mut st = PlannerState::new(&ctx);
        let mk_child = |startup: f64, total: f64, rows: f64| {
            let mut n = PlanNode::new(
                NodeKind::Result(ResultNode { exprs: Vec::new(), one_time_filter: None, unscanned: Vec::new() }),
                vec![OutCol { name: "a".into(), ty: TypeId::INT4 }, OutCol { name: "b".into(), ty: TypeId::INT4 }],
            );
            n.est = Estimate { startup_cost: startup, total_cost: total, rows, width: 8 };
            n
        };
        let children = vec![
            mk_child(11.13, 12.74, 14.0),
            mk_child(11.08, 12.68, 14.0),
            mk_child(5.07, 5.71, 6.0),
        ];
        let mut append = st.new_node(
            NodeKind::Append(AppendNode {
                children,
                merge: Vec::new(),
                rels: vec![1, 2],
                prune: None,
                removed: 0,
                partitionwise: false,
            }),
            vec![OutCol { name: "a".into(), ty: TypeId::INT4 }, OutCol { name: "b".into(), ty: TypeId::INT4 }],
        );
        append.est = Estimate { startup_cost: 11.13, total_cost: 31.30, rows: 34.0, width: 8 };
        let k1 = BoundExpr::column(0, 1, 1, TypeId::INT4);
        let k2 = BoundExpr::column(0, 1, 2, TypeId::INT4);
        let sort_keys = vec![
            SortKeySpec { expr: k1.clone(), descending: false, nulls_first: false, collation: 0, using_op: None },
            SortKeySpec { expr: k2.clone(), descending: false, nulls_first: false, collation: 0, using_op: None },
        ];
        let mut sort_node = st.new_node(
            NodeKind::Sort(Box::new(SortNode { input: append, keys: sort_keys.clone(), limit: None, presorted: 0 })),
            vec![OutCol { name: "a".into(), ty: TypeId::INT4 }, OutCol { name: "b".into(), ty: TypeId::INT4 }],
        );
        sort_node.est = Estimate { startup_cost: 32.1648, total_cost: 32.2498, rows: 34.0, width: 8 };
        let mut group = st.new_node(
            NodeKind::Aggregate(Box::new(AggregateNode {
                strategy: AggStrategy::Sorted,
                input: sort_node,
                group_keys: vec![k1, k2],
                aggs: Vec::new(),
                grouping_sets: None,
                expected_groups: vec![34.0],
                having: None,
                split: AggSplit::Simple,
                rollups: Vec::new(),
                dependent: Vec::new(),
                key_order: Vec::new(),
            })),
            vec![OutCol { name: "a".into(), ty: TypeId::INT4 }, OutCol { name: "b".into(), ty: TypeId::INT4 }],
        );
        group.est = Estimate { startup_cost: 32.1648, total_cost: 32.4198, rows: 34.0, width: 8 };
        let out = split(&mut st, group, true, false)?;
        let NodeKind::Aggregate(outer_agg) = &out.kind else { panic!("expected outer Group, got {:?}", out.kind) };
        let NodeKind::Append(ma) = &outer_agg.input.kind else { panic!("expected Merge Append, got {:?}", outer_agg.input.kind) };
        assert_eq!(ma.merge.len(), 2);
        assert_eq!(ma.children.len(), 3);
        assert!(ma.children.iter().all(|c| matches!(c.kind, NodeKind::Aggregate(_))));
        assert!(out.est.startup_cost < 32.1648, "startup should beat Sort: {}", out.est.startup_cost);
        assert!((out.est.startup_cost - 31.76).abs() < 0.05, "got {}", out.est.startup_cost);
        assert!((out.est.total_cost - 32.63).abs() < 0.05, "got {}", out.est.total_cost);
        Ok(())
    }

    #[test]
    fn full_partkey_grouping_prop_matches_partition_key_names() -> Result<()> {
        use pgarbor_catalog::ddl::spec::{ColumnSpec, CreateTableSpec, PartitionKeyItemSpec, PartitionKeySpec};
        use pgarbor_catalog::model::relation::{Persistence, RelKind};
        use pgarbor_catalog::snapshot::CatalogSnapshot;
        use pgarbor_types::TypeId;

        let (mut kv, env) = testing::bootstrapped()?;
        let (mut parent_oid, mut leaf_oid) = (0, 0);
        let mut parent_spec = CreateTableSpec {
            namespace: 2200,
            name: "pagg_t".into(),
            owner: 10,
            kind: RelKind::PartitionedTable,
            persistence: Persistence::Permanent,
            columns: vec![ColumnSpec::new("x", TypeId::INT4), ColumnSpec::new("y", TypeId::INT4)],
            constraints: Vec::new(),
            options: Vec::new(),
            if_not_exists: false,
            inherits: Vec::new(),
            extra: Default::default(),
        };
        parent_spec.extra.partition_key = Some(PartitionKeySpec {
            strategy: b'r',
            items: vec![PartitionKeyItemSpec::column("x".into())],
        });
        let leaf_spec = CreateTableSpec {
            namespace: 2200,
            name: "pagg_t_p1".into(),
            owner: 10,
            kind: RelKind::Table,
            persistence: Persistence::Permanent,
            columns: vec![ColumnSpec::new("x", TypeId::INT4), ColumnSpec::new("y", TypeId::INT4)],
            constraints: Vec::new(),
            options: Vec::new(),
            if_not_exists: false,
            inherits: Vec::new(),
            extra: Default::default(),
        };
        testing::run(&mut kv, &env, |t| {
            parent_oid = t.create_table(&parent_spec)?.expect("parent").table;
            leaf_oid = t.create_table(&leaf_spec)?.expect("leaf").table;
            Ok(())
        })?;
        let env = env.with_snapshot(CatalogSnapshot::load(&kv)?);
        let ctx = PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: PlanOptions::default(),
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let mut st = PlannerState::new(&ctx);
        st.partitioned_scans.insert(
            (0, 1),
            PartNode {
                key: None,
                table: parent_oid,
                parts: vec![PartNode { key: None, parts: Vec::new(), table: leaf_oid }],
            },
        );
        let gk_x = vec![crate::plan::Prop {
            key: "Group Key".into(),
            value: crate::plan::PropValue::List(vec!["pagg_t.x".into()]),
        }];
        let gk_y = vec![crate::plan::Prop {
            key: "Group Key".into(),
            value: crate::plan::PropValue::List(vec!["pagg_t.y".into()]),
        }];
        assert!(is_full_partkey_grouping_prop(&st, leaf_oid, &gk_x));
        assert!(!is_full_partkey_grouping_prop(&st, leaf_oid, &gk_y));
        assert!(!is_full_partkey_grouping_prop(&st, 99999, &gk_x));
        Ok(())
    }
}
