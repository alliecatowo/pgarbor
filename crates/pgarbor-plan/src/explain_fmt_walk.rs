//! Plan-tree inspection helpers for EXPLAIN formatting (expressions, subplans, parallelism, scans).
use super::{vstr, Val};
use crate::context::PlanOptions;
use crate::plan::{
    AggSplit, AggStrategy, DistinctStrategy, JoinType, KeyEq, NodeKind, PlanNode, SubPlanDef,
    TableRef, TidTest,
};
use pgarbor_common::{PgError, SqlState};
use pgarbor_sql::ir::{BoundExpr, ExprKind, FrameBound, SubLinkKind};

/// Whether nodes of this kind are switched off by an `enable_*` parameter.
pub(crate) fn is_disabled(kind: &NodeKind, on: &PlanOptions) -> bool {
    match kind {
        NodeKind::SeqScan(s) => match &s.tid {
            Some(tid) => !tid.tests.contains(&TidTest::Current) && !on.enable_tidscan,
            None => s.sample.is_none() && !on.enable_seqscan,
        },
        NodeKind::VirtualScan(s) => s.sample.is_none() && !on.enable_seqscan,
        NodeKind::IndexScan(_) => !on.enable_indexscan,
        NodeKind::BitmapHeapScan(_) => !on.enable_bitmapscan,
        NodeKind::NestedLoop(_) => !on.enable_nestloop,
        NodeKind::HashJoin(_) => !on.enable_hashjoin,
        NodeKind::MergeJoin(_) => !on.enable_mergejoin,
        NodeKind::Aggregate(a) => matches!(a.strategy, AggStrategy::Hashed) && !on.enable_hashagg,
        NodeKind::Distinct(d) => matches!(d.strategy, DistinctStrategy::Hashed) && !on.enable_hashagg,
        NodeKind::SetOp(s) => !s.sorted && !on.enable_hashagg,
        NodeKind::Sort(s) => s.presorted == 0 && !on.enable_sort,
        NodeKind::Materialize(_) => !on.enable_material,
        NodeKind::Memoize(_) => !on.enable_memoize,
        _ => false,
    }
}

pub(super) fn join_name(join: JoinType) -> &'static str {
    match join {
        JoinType::Inner => "Inner",
        JoinType::Left => "Left",
        JoinType::Right => "Right",
        JoinType::Full => "Full",
        JoinType::Semi => "Semi",
        JoinType::Anti => "Anti",
        JoinType::RightSemi => "Right Semi",
        JoinType::RightAnti => "Right Anti",
    }
}

pub(super) fn table_extra(table: &TableRef, verbose: bool) -> Vec<(&'static str, Val)> {
    let mut x = vec![("Relation Name", vstr(&table.name))];
    if verbose {
        x.push(("Schema", vstr(crate::explain::schema_shown(&table.schema))));
    }
    x.push(("Alias", vstr(&table.alias)));
    x
}

/// The scans and Appends that the participants above `node` share out.
pub(super) fn parallel_aware(node: &PlanNode, found: &mut Vec<*const PlanNode>) {
    match &node.kind {
        NodeKind::SeqScan(_) | NodeKind::IndexScan(_) | NodeKind::BitmapHeapScan(_) => found.push(node),
        NodeKind::Append(_) => {
            found.push(node);
            node.children().into_iter().for_each(|c| parallel_aware(c, found));
        }
        NodeKind::HashJoin(n) => {
            if n.parallel {
                found.push(node);
                parallel_aware(&n.inner, found);
            }
            parallel_aware(&n.outer, found);
        }
        NodeKind::NestedLoop(n) => parallel_aware(&n.outer, found),
        NodeKind::MergeJoin(n) => parallel_aware(&n.left, found),
        NodeKind::Aggregate(a) if a.split != AggSplit::Partial => {}
        _ => node.children().into_iter().for_each(|c| parallel_aware(c, found)),
    }
}

pub(super) fn appends_below(node: &PlanNode, found: &mut Vec<*const PlanNode>) {
    if matches!(node.kind, NodeKind::Append(_)) {
        found.push(node);
    }
    node.children().into_iter().for_each(|child| appends_below(child, found));
}

pub(super) fn hidden_node() -> PgError {
    PgError::new(SqlState::INTERNAL_ERROR, "EXPLAIN: a hidden plan node reached the renderer")
}

/// The child that replaces a hidden (`Project` / `Filter`) node.
pub(super) fn hidden_input(kind: &NodeKind) -> Option<&PlanNode> {
    match kind {
        NodeKind::Project(p) if p.shown.is_none() => Some(&p.input),
        NodeKind::Filter(f) if !f.gate => Some(&f.input),
        NodeKind::Gather(g) if g.hidden => Some(&g.input),
        NodeKind::BindCtes(b) => Some(&b.input),
        _ => None,
    }
}

/// Every expression stored directly in a node (not in its children, not inside sub-plan bodies).
pub(super) fn node_exprs(kind: &NodeKind) -> Vec<&BoundExpr> {
    let mut v: Vec<&BoundExpr> = Vec::new();
    match kind {
        NodeKind::Gather(_) => {}
        NodeKind::Result(n) => {
            v.extend(n.exprs.iter());
            v.extend(n.one_time_filter.iter());
        }
        NodeKind::SeqScan(n) => {
            v.extend(n.sample.iter().flat_map(|s| s.exprs()));
            v.extend(n.filter.iter());
        }
        NodeKind::IndexScan(n) => {
            for k in &n.bounds.eq {
                match k {
                    KeyEq::Value(e) | KeyEq::AnyOf(e) => v.push(e),
                    KeyEq::IsNull => {}
                }
            }
            if let Some(r) = &n.bounds.lower {
                v.push(&r.value);
            }
            if let Some(r) = &n.bounds.upper {
                v.push(&r.value);
            }
            v.extend(n.method.iter().flat_map(|m| m.values()));
            v.extend(n.index_cond.iter());
            v.extend(n.method.iter().flat_map(|m| &m.order_by));
            v.extend(n.filter.iter());
        }
        NodeKind::BitmapHeapScan(n) => {
            v.extend(n.recheck.iter());
            v.extend(n.filter.iter());
        }
        NodeKind::BitmapIndexScan(n) => {
            v.extend(n.probes.iter().filter_map(|p| p.test.value()));
            v.extend(n.bounds.iter().flat_map(|b| b.values()));
        }
        NodeKind::BitmapAnd(_) | NodeKind::BitmapOr(_) => {}
        NodeKind::ForeignScan(s) => v.extend(s.filter.iter()),
        NodeKind::VirtualScan(n) => {
            v.extend(n.sample.iter().flat_map(|s| s.exprs()));
            for (_, e) in n.eq_filters.iter() {
                v.push(e);
            }
            v.extend(n.filter.iter());
        }
        NodeKind::ValuesScan(n) => {
            for row in &n.rows {
                v.extend(row.iter());
            }
            v.extend(n.filter.iter());
        }
        NodeKind::FunctionScan(n) => {
            for f in &n.funcs {
                v.push(&f.expr);
            }
            v.extend(n.filter.iter());
        }
        NodeKind::CteScan(n) => v.extend(n.filter.iter()),
        NodeKind::WorkTableScan(n) => v.extend(n.filter.iter()),
        NodeKind::TransitionScan(n) => v.extend(n.filter.iter()),
        NodeKind::Filter(n) => v.push(&n.predicate),
        NodeKind::BindCtes(n) => v.extend(n.binds.iter().flat_map(|b| &b.params)),
        NodeKind::Project(n) => v.extend(n.exprs.iter()),
        NodeKind::ProjectSet(n) => v.extend(n.exprs.iter()),
        NodeKind::NestedLoop(n) => {
            v.extend(n.inner_params.iter());
            v.extend(n.qual.iter());
        }
        NodeKind::HashJoin(n) => {
            v.extend(n.outer_keys.iter());
            v.extend(n.inner_keys.iter());
            v.extend(n.qual.iter());
        }
        NodeKind::MergeJoin(n) => {
            for k in n.left_keys.iter().chain(n.right_keys.iter()) {
                v.push(&k.expr);
            }
            v.extend(n.qual.iter());
        }
        NodeKind::Aggregate(n) => {
            v.extend(n.group_keys.iter());
            for a in &n.aggs {
                v.extend(a.args.iter());
                v.extend(a.direct_args.iter());
                v.extend(a.filter.iter());
                for s in &a.order_by {
                    v.push(&s.expr);
                }
            }
            v.extend(n.having.iter());
        }
        NodeKind::WindowAgg(n) => {
            v.extend(n.partition_by.iter());
            for s in &n.order_by {
                v.push(&s.expr);
            }
            for b in [&n.frame.start, &n.frame.end] {
                match b {
                    FrameBound::Preceding(e) | FrameBound::Following(e) => v.push(e),
                    FrameBound::UnboundedPreceding | FrameBound::CurrentRow | FrameBound::UnboundedFollowing => {}
                }
            }
            for f in &n.funcs {
                v.extend(f.args.iter());
                v.extend(f.filter.iter());
            }
            v.extend(n.run_condition.iter());
            v.extend(n.filter.iter());
        }
        NodeKind::Sort(n) => {
            for s in &n.keys {
                v.push(&s.expr);
            }
        }
        NodeKind::Limit(n) => {
            v.extend(n.count.iter());
            v.extend(n.offset.iter());
            for s in &n.ties_keys {
                v.push(&s.expr);
            }
        }
        NodeKind::ModifyTable(n) => {
            if let Some(ins) = &n.insert {
                for (_, e) in ins.defaults.iter().chain(ins.generated.iter()) {
                    v.push(e);
                }
                if let Some(cs) = &ins.on_conflict
                    && let crate::plan::ConflictPlanAction::DoUpdate { assignments, where_ } = &cs.action {
                        for (_, e) in assignments {
                            v.push(e);
                        }
                        v.extend(where_.iter());
                    }
            }
            if let Some(upd) = &n.update {
                for (_, e) in upd.assignments.iter().chain(upd.generated.iter()) {
                    v.push(e);
                }
            }
            v.extend(n.returning.iter());
            if let Some(mg) = &n.merge {
                v.extend(mg.on_condition.iter());
                for action in &mg.actions {
                    v.extend(action.condition.iter());
                    match &action.kind {
                        crate::plan::MergePlanActionKind::Update(u) => {
                            for (_, e) in u.assignments.iter().chain(&u.generated) {
                                v.push(e);
                            }
                        }
                        crate::plan::MergePlanActionKind::Insert { values, spec } => {
                            v.extend(values.iter());
                            for (_, e) in spec.defaults.iter().chain(&spec.generated) {
                                v.push(e);
                            }
                        }
                        _ => {}
                    }
                }
            }
            for (_, _, e) in &n.target.checks {
                v.push(e);
            }
            v.extend(n.target.wco.iter().map(|w| &w.expr));
        }
        NodeKind::Memoize(_)
        | NodeKind::Distinct(_)
        | NodeKind::SetOp(_)
        | NodeKind::Materialize(_)
        | NodeKind::LockRows(_) => {}
        NodeKind::Append(n) => v.extend(n.merge.iter().map(|k| &k.expr)),
    }
    v
}

/// Whether `node` forwards `self.inherited` sub-plans (from `UPDATE` assignments) through to its
/// first child instead of attaching them to itself (PG `inherit:2088`).
pub(super) fn passes_inherited(kind: &NodeKind) -> bool {
    matches!(kind, NodeKind::Append(a) if !a.children.is_empty())
        || hidden_input(kind).is_some_and(|input| passes_inherited(&input.kind))
}

/// Whether `below` is planned as part of the query of `top`: at its level, or in a sub-select that PostgreSQL merges into it.
pub(super) fn same_query_level(parent: &PlanNode, below: &PlanNode) -> bool {
    let merged = |n: &PlanNode| matches!(&n.kind, NodeKind::Project(p) if p.scan.as_ref().is_some_and(|s| s.merged));
    // The scan of a sub-query that was not merged ends its level: the init plans of the sub-query stay below it (PG
    // attaches them to the top node of the sub-query's own plan).
    let boundary = matches!(&parent.kind, NodeKind::Project(p) if p.scan.as_ref().is_some_and(|s| !s.merged));
    (!boundary && parent.level == below.level) || merged(parent) || merged(below)
}

/// Allow `ModifyTable` (`UPDATE v2 SET ...` over nested `security_barrier` views, bug #17972) to
/// hoist an `InitPlan` carried by a gated `Filter` directly inside the unmerged `Subquery Scan`
/// on the target table, while keeping `OFFSET 0` subquery `InitPlan`s inside the subquery.
pub(super) fn barrier_view_gate_node<'a>(
    node: &'a PlanNode,
    outer_level: u32,
    target_oids: &[pgarbor_common::Oid],
) -> Option<&'a PlanNode> {
    if target_oids.is_empty() {
        return None;
    }
    let NodeKind::Project(p) = &node.kind else { return None };
    if !p.scan.as_ref().is_some_and(|s| !s.merged && s.level == outer_level) {
        return None;
    }
    let mut cur = &p.input;
    while let Some(input) = hidden_input(&cur.kind) {
        cur = input;
    }
    let NodeKind::Filter(f) = &cur.kind else { return None };
    if !f.gate {
        return None;
    }
    let matches_target = match &f.input.kind {
        NodeKind::SeqScan(s) => target_oids.contains(&s.table.oid),
        NodeKind::IndexScan(s) => target_oids.contains(&s.table.oid),
        NodeKind::BitmapHeapScan(s) => target_oids.contains(&s.table.oid),
        _ => false,
    };
    matches_target.then_some(cur)
}

/// Sub-plan ids referenced by the node's own expressions (sorted, unique).
/// Whether the sub-plan is an init plan for PostgreSQL, which never makes one of `ANY` or `ALL`, whether or not their
/// rows are kept.
pub(super) fn shown_as_init_plan(def: &SubPlanDef) -> bool {
    def.is_initplan && !matches!(def.kind, SubLinkKind::Any | SubLinkKind::All)
}

pub(super) fn collect_subtree_subplans(node: &PlanNode, out: &mut Vec<u32>) {
    for e in node_exprs(&node.kind) {
        e.walk(&mut |x: &BoundExpr| {
            if let ExprKind::SubPlan(sp) = &x.kind {
                out.push(sp.plan_id);
            }
            true
        });
    }
    for child in node.children() {
        collect_subtree_subplans(child, out);
    }
}

pub(super) fn owned_subplan_ids(node: &PlanNode) -> Vec<u32> {
    let mut ids: Vec<u32> = Vec::new();
    for e in node_exprs(&node.kind) {
        e.walk(&mut |x: &BoundExpr| {
            if let ExprKind::SubPlan(sp) = &x.kind {
                ids.push(sp.plan_id);
            }
            true
        });
    }
    // The init plans whose values say which partitions an `Append` reads are shown with it, not with its first child.
    if let NodeKind::Append(append) = &node.kind
        && let Some(prune) = &append.prune {
            prune.init_plans(&mut ids);
        }
    if matches!(&node.kind, NodeKind::ModifyTable(m) if m.merge.is_some()) {
        // Preserve `node_exprs` order for MERGE actions (`action->qual` before `action->targetList`,
        // matching PG `ExecInitMerge`).
        let mut seen = Vec::with_capacity(ids.len());
        ids.retain(|id| {
            if seen.contains(id) {
                false
            } else {
                seen.push(*id);
                true
            }
        });
    } else {
        ids.sort_unstable();
        ids.dedup();
    }
    ids
}

/// The tables that the scans under `node` read, and whether an `Append` there lost children when the plan started.
pub(super) fn scans_below(node: &PlanNode, scans: &mut Vec<(u32, Option<u32>, pgarbor_common::Oid, String)>, removed: &mut bool) {
    // Match `(level, rt)` when the scan exposes a range entry (pre-setrefs), or `(oid, alias)`
    // after `setrefs::finalize` clears `node.vars`, so a MERGE source scan of the same partition
    // leaf does not keep a pruned target partition in `Merge on <part>` (`partition_prune:4802`).
    let table_info = match &node.kind {
        NodeKind::SeqScan(scan) => Some((scan.table.oid, scan.table.alias.clone())),
        NodeKind::IndexScan(scan) => Some((scan.table.oid, scan.table.alias.clone())),
        NodeKind::BitmapHeapScan(scan) => Some((scan.table.oid, scan.table.alias.clone())),
        _ => None,
    };
    if let Some((oid, alias)) = table_info {
        let rt = crate::explain_names::scanned_table(node).map(|(_, rt)| rt);
        scans.push((node.level, rt, oid, alias));
    }
    *removed |= matches!(&node.kind, NodeKind::Append(a) if a.removed > 0);
    for child in node.children() {
        scans_below(child, scans, removed);
    }
}
