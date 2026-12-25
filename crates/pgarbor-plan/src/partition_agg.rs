//! `enable_partitionwise_aggregate` (PG `create_partitionwise_grouping_paths`). Where the grouping keys include the
//! partition key, so that every group has its rows in one partition, each partition is aggregated by itself and the
//! results are appended, level by level of a partitioned partition (`PARTITIONWISE_AGGREGATE_FULL`). Otherwise each
//! partition is aggregated as far as transition states, the results are appended, and a final step combines the states
//! (`PARTITIONWISE_AGGREGATE_PARTIAL`).
use pgarbor_catalog::partition::{keeps_byte_order, key_items};
use pgarbor_common::{Oid, PgError, Result};
use pgarbor_sql::ir::{BoundExpr, ExprKind};

use crate::context::PlannerState;
use crate::cost;
use crate::inherit::Member;
use crate::scan_cost::Cost;
use crate::plan::{AggSplit, AggStrategy, AggregateNode, AppendNode, Estimate, NodeKind, PlanNode, SortKeySpec};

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
    fn bare(mut e: &BoundExpr) -> &BoundExpr {
        loop {
            e = match &e.kind {
                ExprKind::Cast(cast) if cast.plan.is_noop() => &cast.arg,
                ExprKind::Collate(c) => &c.arg,
                _ => return e,
            };
        }
    }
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
        crate::partitionwise::same(bare(g), bare(k))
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
pub(crate) fn by_partition(st: &mut PlannerState, level: u32, node: PlanNode, merge_ordered: bool) -> Result<PlanNode> {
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
    split(st, node)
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
    let share = 1.0 / append.children.len().max(1) as f64;
    aggregate.expected_groups.iter_mut().for_each(|g| *g = (*g * share).max(1.0));
    let mut children = std::mem::take(&mut append.children);
    let mut ests = Vec::with_capacity(children.len());
    let shell = Template { aggregate, sort, project, node: node.clone_without_children(NodeKind::Append(AppendNode::default())), share, merge: sub_merge };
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
    share: f64,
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
        sorted.est = Estimate { rows: child.est.rows, ..sorted.est };
        if let NodeKind::Sort(s) = &mut sorted.kind {
            s.input = child;
        }
        sorted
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
        let mut est = self.node.est;
        est.rows = (est.rows * self.share).max(1.0);
        est.startup_cost *= self.share;
        est.total_cost *= self.share;
        ests.push(est);
        let input = self.sorted(child);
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
            if next.parts.is_empty() {
                if let Some(at) = scans.iter().position(|s| table_of(s) == Some(next.table)) {
                    leaves.push(scans.remove(at));
                }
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
                let mut est = self.node.est;
                est.rows = (est.rows * self.share).max(1.0);
                est.startup_cost *= self.share;
                est.total_cost *= self.share;
                ests.push(est);
                let whole = self.aggregate_over(st, input, est);
                out.push(split(st, whole)?);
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
    est.total_cost -= 0.5 * cost::CPU_TUPLE_COST * est.rows;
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

/// `node`, an aggregate over the partitions of a table, as partial aggregates and a final one, if that is cheaper.
fn split(st: &mut PlannerState, mut node: PlanNode) -> Result<PlanNode> {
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
    let whole = step(&a.input.est, a.strategy, input_rows, groups, keys, work);
    let mut parts = Vec::with_capacity(append.children.len());
    let mut sort_ests = Vec::with_capacity(append.children.len());
    for child in &append.children {
        let rows = child.est.rows.max(1.0);
        let mut input = child.est;
        if sort.is_some() {
            let sort_cost = 2.0 * cost::CPU_OPERATOR_COST * rows * rows.max(2.0).log2();
            input.total_cost += sort_cost;
            input.startup_cost = input.total_cost;
            input.total_cost += cost::CPU_OPERATOR_COST * rows;
            sort_ests.push(input);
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
    // As PG `add_path`: totals within a percent of each other leave it to the startup costs, and where those are
    // close too, to whichever total is lower.
    let near = |a: f64, b: f64| a <= b * 1.01 && b <= a * 1.01;
    let keep = if near(finish.total, whole.total) && !near(finish.startup, whole.startup) {
        finish.startup > whole.startup
    } else {
        finish.total >= whole.total
    };
    if keep {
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
