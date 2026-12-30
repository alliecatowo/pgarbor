//! Tree builder state, root/CTE/sub-plan block assembly, and space properties.
use super::walk::{
    barrier_view_gate_node, collect_subtree_subplans, owned_subplan_ids, same_query_level,
    shown_as_init_plan,
};
use super::{
    int_prop, text_prop, ActualStats, CacheReport, ExplainOptions, ExplainSession,
    IncrementalReport, NodeActual, ScanCounters, SortMethod, SortReport, TNode,
};
use crate::explain::ATTACH_CTES_PROP;
use crate::plan::{CteBodyPlan, NodeKind, Plan, PlanNode, Prop, PropValue};
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_sql::ir::{BoundExpr, ExplainFormat, ExprKind};

/// `Sort Method` and `Storage`, which stand behind everything else.
pub(super) fn space_props(scan: &ScanCounters, text: bool) -> Vec<Prop> {
    let mut props = Vec::new();
    if let Some(SortReport { method, space }) = scan.sort {
        if text {
            props.push(text_prop("Sort Method", format!("{}  {}: {}kB", method.name(), space.name(), space.kilobytes)));
        } else {
            props.push(text_prop("Sort Method", method.name().to_string()));
            props.push(int_prop("Sort Space Used", space.kilobytes));
            props.push(text_prop("Sort Space Type", space.name().to_string()));
        }
    }
    if text {
        for &(worker, SortReport { method, space }) in &scan.worker_sorts {
            if method == SortMethod::InProgress {
                continue;
            }
            props.push(text_prop(
                &format!("Worker {worker}"),
                format!(" Sort Method: {}  {}: {}kB", method.name(), space.name(), space.kilobytes),
            ));
        }
    }
    if let Some(IncrementalReport { full, prefix }) = scan.incremental {
        props.extend(full.prop("Full-sort", text));
        props.extend(prefix.prop("Pre-sorted", text));
    }
    if let Some(CacheReport { hits, misses, evictions, overflows, kilobytes }) = scan.cache {
        if text {
            let rest = format!("Evictions: {evictions}  Overflows: {overflows}  Memory Usage: {kilobytes}kB");
            props.push(text_prop("Hits", format!("{hits}  Misses: {misses}  {rest}")));
        } else {
            props.push(int_prop("Cache Hits", hits));
            props.push(int_prop("Cache Misses", misses));
            props.push(int_prop("Cache Evictions", evictions));
            props.push(int_prop("Cache Overflows", overflows));
            props.push(int_prop("Peak Memory Usage", kilobytes));
        }
    }
    if let Some(space) = scan.storage {
        if text {
            props.push(text_prop("Storage", format!("{}  Maximum Storage: {}kB", space.name(), space.kilobytes)));
        } else {
            props.push(text_prop("Storage", space.name().to_string()));
            props.push(int_prop("Maximum Storage", space.kilobytes));
        }
    }
    props
}

/// Actuals of `Project` and `Filter` nodes, which are shown as part of the node below them.
#[derive(Clone)]
pub(super) struct Hidden {
    /// Of the uppermost one.
    pub(super) result: NodeActual,
    pub(super) filters: bool,
}

impl Hidden {
    /// The actuals of the node below, which returns what the hidden nodes do.
    pub(super) fn over(self, node: NodeActual) -> NodeActual {
        let NodeActual { rows, loops, startup_ms, total_ms, buffers, .. } = self.result;
        let removed_by_filter = match node.removed_by_filter {
            removed if self.filters => Some(removed.unwrap_or(0.0) + (node.rows - rows).max(0.0)),
            removed => removed,
        };
        NodeActual { rows, loops, startup_ms, total_ms, removed_by_filter, scan: node.scan, buffers }
    }
}

pub(super) struct Builder<'a> {
    pub(super) plan: &'a Plan,
    pub(super) opts: &'a ExplainOptions,
    pub(super) session: &'a ExplainSession,
    pub(super) actual: Option<&'a ActualStats>,
    /// Labels come from `node_label` only for the text format.
    pub(super) want_labels: bool,
    /// Index of the next node in the actuals: pre-order over the main tree, each sub-plan and each CTE.
    pub(super) next_index: usize,
    /// Where each sub-plan starts in the actuals (`first_nodes`); empty without them.
    pub(super) first_nodes: Vec<usize>,
    /// Where each CTE starts in the actuals (`first_nodes`); empty without them.
    pub(super) cte_first_nodes: Vec<usize>,
    /// The nodes right above the next one that are not shown.
    pub(super) hidden: Option<Hidden>,
    /// The nodes the participants of a `Gather` shown above them share the work of.
    pub(super) aware: Vec<*const PlanNode>,
    /// Sub-plans already rendered (each is printed once, under the first node that owns it).
    pub(super) printed: Vec<bool>,
    /// CTEs already rendered (each is printed once, under its owning `BindCtes` node or root).
    pub(super) cte_printed: Vec<bool>,
    /// Nodes under the top node of their query level, which prints their init plans.
    pub(super) below_top: std::collections::HashSet<*const PlanNode>,
    /// Sub-plans that the new values of an UPDATE compute in its input: the input owns them, as PG's target list does.
    pub(super) inherited: Vec<u32>,
}

impl<'a> Builder<'a> {
    /// Root node, the CTE blocks, and every sub-plan no node of the tree references (so nothing is lost).
    pub(super) fn build_root(&mut self) -> Result<TNode> {
        let plan = self.plan;
        let mut root = self.build_node(&plan.root, "", None)?;
        let mut root_inits = Vec::new();
        let mut arrows = Vec::new();
        let mut root_subs = Vec::new();
        for child in root.children.drain(..) {
            let rel = child.rel;
            match rel {
                "InitPlan" => root_inits.push(child),
                "SubPlan" => root_subs.push(child),
                _ => arrows.push(child),
            }
        }
        let mut cte_blocks = Vec::new();
        for id in 0..plan.ctes.len() {
            if let Some(block) = self.cte_block(id)? {
                cte_blocks.push(block);
            }
        }
        let mut fb_inits = Vec::new();
        let mut fb_subs = Vec::new();
        for id in 0..plan.subplans.len() {
            if plan.subplans[id].n_params > 0 {
                continue;
            }
            if let Some(block) = self.subplan_block(id)? {
                if block.rel == "InitPlan" {
                    fb_inits.push(block);
                } else {
                    fb_subs.push(block);
                }
            }
        }
        if !fb_inits.is_empty() {
            root_inits.append(&mut fb_inits);
            root_inits.sort_by_key(|b| {
                b.heading
                    .as_deref()
                    .and_then(|h| h.strip_prefix("InitPlan "))
                    .and_then(|n| n.parse::<usize>().ok())
                    .unwrap_or(usize::MAX)
            });
        }
        let mut children = cte_blocks;
        children.append(&mut root_inits);
        children.append(&mut arrows);
        children.append(&mut root_subs);
        children.append(&mut fb_subs);
        root.children = children;
        Ok(root)
    }

    /// Block for CTE `id`, or `None` when it was already printed.
    pub(super) fn cte_block(&mut self, id: usize) -> Result<Option<TNode>> {
        let cte = self.plan.ctes.get(id).ok_or_else(|| {
            PgError::new(SqlState::INTERNAL_ERROR, format!("EXPLAIN: CTE {} is not defined", id))
        })?;
        if self.cte_printed[id] {
            return Ok(None);
        }
        self.cte_printed[id] = true;
        let first = self.cte_first_nodes.get(id).copied().unwrap_or(0);
        let next = std::mem::replace(&mut self.next_index, first);
        let heading = format!("CTE {}", cte.name);
        let block = match &cte.body {
            CteBodyPlan::Query(n) | CteBodyPlan::Modify(n) => {
                self.build_node(n, "InitPlan", Some(heading))?
            }
            CteBodyPlan::Recursive { non_recursive, recursive, .. } => {
                let actual = self.next_actual();
                let first = self.build_node(non_recursive, "Outer", None)?;
                let second = self.build_node(recursive, "Inner", None)?;
                let text = self.opts.format == ExplainFormat::Text;
                let worker_sorts = actual.as_ref().map(|a| a.scan.worker_sorts.clone()).unwrap_or_default();
                let props = actual.as_ref().map(|a| space_props(&a.scan, text)).unwrap_or_default();
                TNode {
                    label: "Recursive Union".to_string(),
                    node_type: "Recursive Union".to_string(),
                    extra: Vec::new(),
                    rel: "InitPlan",
                    heading: Some(heading),
                    cost: first.cost.is_some().then(|| crate::initplans::cte_estimate(&cte.body)),
                    actual: actual.map(NodeActual::per_loop),
                    aware: false,
                    disabled: false,
                    members: Vec::new(),
                    props,
                    worker_sorts,
                    children: vec![first, second],
                }
            }
        };
        self.next_index = next;
        Ok(Some(block))
    }

    /// Block for sub-plan `id`, or `None` when it was already printed.
    pub(super) fn subplan_block(&mut self, id: usize) -> Result<Option<TNode>> {
        let plan = self.plan;
        let body = plan.subplans.get(id).ok_or_else(|| {
            PgError::new(SqlState::INTERNAL_ERROR, format!("EXPLAIN: sub-plan {} is not defined", id))
        })?;
        if self.printed[id] {
            return Ok(None);
        }
        self.printed[id] = true;
        let first = self.first_node(id);
        let next = std::mem::replace(&mut self.next_index, first);
        let block = if shown_as_init_plan(body) {
            self.build_node(&body.plan, "InitPlan", Some(format!("InitPlan {}", body.plan_num + 1)))
        } else {
            self.build_node(&body.plan, "SubPlan", Some(format!("SubPlan {}", body.plan_num + 1)))
        };
        self.next_index = next;
        block.map(Some)
    }

    /// Index in the actuals of the first node of sub-plan `id`; one past the last sub-plan for the CTEs.
    fn first_node(&self, id: usize) -> usize {
        self.first_nodes.get(id).copied().unwrap_or(0)
    }

    /// The actuals of the node that comes next in their order.
    pub(super) fn next_actual(&mut self) -> Option<NodeActual> {
        self.next_index += 1;
        self.actual.and_then(|stats| stats.nodes.get(self.next_index - 1).cloned())
    }

    /// Correlated sub-plans in the new values of an UPDATE, which PG evaluates in the input of the ModifyTable (its target
    /// list); the input shows them. Init plans stay with the ModifyTable.
    pub(super) fn input_subplans(&self, node: &PlanNode) -> Vec<u32> {
        let NodeKind::ModifyTable(m) = &node.kind else { return Vec::new() };
        let Some(update) = &m.update else { return Vec::new() };
        let mut ids = Vec::new();
        for (_, e) in &update.assignments {
            e.walk(&mut |x: &BoundExpr| {
                if let ExprKind::SubPlan(sp) = &x.kind {
                    ids.push(sp.plan_id);
                }
                true
            });
        }
        ids.retain(|id| self.plan.subplans.get(*id as usize).is_some_and(|d| !d.is_initplan));
        ids.sort_unstable();
        ids.dedup();
        ids
    }

    /// Sub-plan IDs referenced only by a `HashJoin`'s `inner_keys` (evaluated inside its `Hash` child).
    pub(super) fn hash_subplans(&self, node: &PlanNode) -> Vec<u32> {
        let NodeKind::HashJoin(h) = &node.kind else { return Vec::new() };
        let collect = |exprs: &[BoundExpr], out: &mut Vec<u32>| {
            for e in exprs {
                e.walk(&mut |x: &BoundExpr| {
                    if let ExprKind::SubPlan(sp) = &x.kind {
                        out.push(sp.plan_id);
                    }
                    true
                });
            }
        };
        let mut inner_ids = Vec::new();
        collect(&h.inner_keys, &mut inner_ids);
        let mut outer_ids = Vec::new();
        collect(&h.outer_keys, &mut outer_ids);
        if let Some(q) = &h.qual {
            collect(std::slice::from_ref(q), &mut outer_ids);
        }
        inner_ids.retain(|id| {
            !outer_ids.contains(id)
                && self.plan.subplans.get(*id as usize).is_some_and(|d| !d.is_initplan)
        });
        inner_ids.sort_unstable();
        inner_ids.dedup();
        inner_ids
    }

    /// Non-initplan sub-plan IDs from `MergeSpec::on_condition` that are also referenced inside
    /// `ModifyTable`'s input subtree (so the input join node renders them instead of `Merge`).
    fn merge_on_subplans(&self, node: &PlanNode) -> Vec<u32> {
        let NodeKind::ModifyTable(m) = &node.kind else { return Vec::new() };
        let Some(mg) = &m.merge else { return Vec::new() };
        let Some(on) = &mg.on_condition else { return Vec::new() };
        let mut on_ids = Vec::new();
        on.walk(&mut |x: &BoundExpr| {
            if let ExprKind::SubPlan(sp) = &x.kind {
                on_ids.push(sp.plan_id);
            }
            true
        });
        if on_ids.is_empty() {
            return Vec::new();
        }
        let mut input_ids = Vec::new();
        collect_subtree_subplans(&m.input, &mut input_ids);
        on_ids.retain(|id| {
            input_ids.contains(id)
                && self.plan.subplans.get(*id as usize).is_some_and(|d| !shown_as_init_plan(d))
        });
        on_ids.sort_unstable();
        on_ids.dedup();
        on_ids
    }

    /// Sub-plan blocks owned by `node` (referenced by its own expressions): initplans, correlated subplans.
    pub(super) fn owned_blocks(&mut self, node: &PlanNode) -> Result<(Vec<TNode>, Vec<TNode>)> {
        let mut inits = Vec::new();
        let mut subs = Vec::new();
        if let NodeKind::BindCtes(b) = &node.kind {
            for bind in &b.binds {
                if let Some(block) = self.cte_block(bind.cte_id as usize)? {
                    inits.push(block);
                }
            }
        }
        for prop in &node.props {
            if prop.key == ATTACH_CTES_PROP
                && let PropValue::List(items) = &prop.value
            {
                for s in items {
                    if let Ok(id) = s.parse::<usize>()
                        && let Some(block) = self.cte_block(id)?
                    {
                        inits.push(block);
                    }
                }
            }
        }
        let mut ids = owned_subplan_ids(node);
        // The sub-plans of the new values belong to the input of the UPDATE (see `input_subplans`),
        // those of a HashJoin's inner_keys belong to its synthetic `Hash` child, and those of a
        // MergeSpec::on_condition present in the input join belong to that join node.
        let moved = self.input_subplans(node);
        let hash_moved = self.hash_subplans(node);
        let merge_on_moved = self.merge_on_subplans(node);
        ids.retain(|id| !moved.contains(id) && !hash_moved.contains(id) && !merge_on_moved.contains(id));
        ids.extend(std::mem::take(&mut self.inherited));
        // For `UPDATE` on nested `security_barrier` views (bug #17972), an outer view's `InitPlan`
        // may be pushed into the inner view's `Subquery Scan` as a gated `Filter`. Collect target
        // OIDs so `same_query_level` can hoist that `InitPlan` onto `Update` without hoisting
        // `OFFSET 0` subquery `InitPlan`s.
        let barrier_targets: Vec<pgarbor_common::Oid> = match &node.kind {
            NodeKind::ModifyTable(m) if !self.plan.view_access.is_empty() => {
                std::iter::once(m.target.table.oid)
                    .chain(m.target.members.iter().map(|mem| mem.table.oid))
                    .collect()
            }
            _ => Vec::new(),
        };
        // PG `SS_attach_initplans`: the top node of a query level has the init plans of the whole level.
        if !self.below_top.contains(&std::ptr::from_ref(node)) {
            let under = |parent| PlanNode::children(parent).into_iter().map(move |child| (parent, child));
            let mut level: Vec<(&PlanNode, &PlanNode)> = under(node).collect();
            let mut extra_inits = Vec::new();
            let is_init = |id: &u32| self.plan.subplans.get(*id as usize).is_some_and(shown_as_init_plan);
            while let Some((parent, below)) = level.pop() {
                if !same_query_level(parent, below) {
                    if let Some(gate) = barrier_view_gate_node(parent, node.level, &barrier_targets)
                        .or_else(|| barrier_view_gate_node(below, node.level, &barrier_targets))
                    {
                        self.below_top.insert(std::ptr::from_ref(gate));
                        extra_inits.extend(owned_subplan_ids(gate).into_iter().filter(is_init));
                    }
                    continue;
                }
                // PG `select_parallel:1217`: keep `InitPlan`s on each `Gather` child of an `Append`
                // instead of hoisting them above the `Append` onto an enclosing `Sort`.
                if matches!(parent.kind, NodeKind::Append(_)) && matches!(below.kind, NodeKind::Gather(_)) {
                    continue;
                }
                // PG `partition_prune:4371`: keep distinct uncorrelated `InitPlan`s attached to
                // their own inner `Append` inside a nested `Parallel Append` rather than hoisting
                // both onto `Gather` (since `setrefs::finalize` clears `PlanNode::level` to 0).
                if let NodeKind::Append(outer) = &parent.kind
                    && crate::optimizer::parallel_append_agg::nested_append_has_distinct_initplans(&self.plan.subplans, outer)
                {
                    continue;
                }
                self.below_top.insert(std::ptr::from_ref(below));
                extra_inits.extend(owned_subplan_ids(below).into_iter().filter(is_init));
                level.extend(under(below));
            }
            extra_inits.sort_unstable();
            extra_inits.dedup();
            for id in extra_inits {
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
        }
        // Keep `InitPlan`s sorted by id while preserving `Merge` action `SubPlan` order
        // (PG `ExecInitMerge` initializes `action->qual` before `action->targetList`).
        if !matches!(&node.kind, NodeKind::ModifyTable(m) if m.merge.is_some()) {
            ids.sort_unstable();
            ids.dedup();
        }
        for id in ids {
            if let Some(block) = self.subplan_block(id as usize)? {
                if block.rel == "InitPlan" {
                    inits.push(block);
                } else {
                    subs.push(block);
                }
            }
        }
        Ok((inits, subs))
    }
}
