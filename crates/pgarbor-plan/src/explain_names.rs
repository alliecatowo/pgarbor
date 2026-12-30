//! The names EXPLAIN gives to the tables of a plan (PG `select_rtable_names_for_explain`, `ruleutils.c`
//! `set_rtable_names`), and which member of an inheritance tree stands for its parent in an expression.
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use pgarbor_sql::ir::{BoundExpr, ExprKind, FrameBound};

use crate::context::PlannerState;
use crate::explain::each_node;
use crate::plan::{
    ConflictPlanAction, CteBodyPlan, KeyEq, MergePlanActionKind, NodeKind, PlanNode, ShownProject, TableRef,
};

/// The table a leaf node reads and its range entry.
pub(crate) fn scanned_table(node: &PlanNode) -> Option<(&TableRef, u32)> {
    let table = match &node.kind {
        NodeKind::SeqScan(s) => &s.table,
        NodeKind::IndexScan(s) => &s.table,
        NodeKind::BitmapHeapScan(s) => &s.table,
        NodeKind::ForeignScan(s) => &s.table,
        NodeKind::VirtualScan(s) => &s.table,
        _ => return None,
    };
    scanned_entry(node).map(|rt| (table, rt))
}

/// The range entry a leaf node reads.
fn scanned_entry(node: &PlanNode) -> Option<u32> {
    let leaf = matches!(
        node.kind,
        NodeKind::SeqScan(_)
            | NodeKind::IndexScan(_)
            | NodeKind::BitmapHeapScan(_)
            | NodeKind::VirtualScan(_)
            | NodeKind::ForeignScan(_)
            | NodeKind::FunctionScan(_)
            | NodeKind::ValuesScan(_)
            | NodeKind::CteScan(_)
            | NodeKind::WorkTableScan(_)
    );
    node.vars.iter().filter(|_| leaf).find_map(|v| match &v.kind {
        ExprKind::Column(c) if c.levels_up == 0 => Some(c.rt_index),
        _ => None,
    })
}

/// The query level and range entry that a node with a label of its own reads: a leaf, or a sub-select in FROM that is
/// shown as a scan of its own.
fn named_entry(node: &PlanNode) -> Option<(u32, u32)> {
    if let NodeKind::Project(p) = &node.kind {
        let scan = p.scan.as_ref().filter(|_| p.shown.is_some())?;
        return Some((scan.level, scan.rt_index));
    }
    scanned_entry(node).map(|rt| (node.level, rt))
}

/// The name in the label of a node.
fn scan_alias(node: &mut PlanNode) -> Option<&mut String> {
    match &mut node.kind {
        NodeKind::SeqScan(s) => Some(&mut s.table.alias),
        NodeKind::IndexScan(s) => Some(&mut s.table.alias),
        NodeKind::BitmapHeapScan(s) => Some(&mut s.table.alias),
        NodeKind::VirtualScan(s) => Some(&mut s.table.alias),
        NodeKind::ForeignScan(s) => Some(&mut s.table.alias),
        NodeKind::ValuesScan(v) => Some(&mut v.alias),
        NodeKind::FunctionScan(f) => Some(&mut f.alias),
        NodeKind::CteScan(c) => Some(&mut c.alias),
        NodeKind::WorkTableScan(w) => Some(&mut w.alias),
        NodeKind::Project(p) => match &mut p.shown {
            Some(ShownProject::Subquery { alias }) => Some(alias),
            _ => None,
        },
        _ => None,
    }
}

/// The range entries that the leaves under `node` read, and whether an `Append` there lost children when the plan
/// started.
fn entries_below(node: &PlanNode, entries: &mut Vec<u32>, removed: &mut bool) {
    entries.extend(scanned_entry(node));
    *removed |= matches!(&node.kind, NodeKind::Append(a) if a.removed > 0);
    for child in node.children() {
        entries_below(child, entries, removed);
    }
}

/// PG `NAMEDATALEN` (`pg_config_manual.h`).
const NAMEDATALEN: usize = 64;

/// PG `ruleutils.c` `set_rtable_names`: build `prefix_<counter>` strictly shorter than `NAMEDATALEN` bytes,
/// dropping trailing characters from `prefix` at UTF-8 boundaries (`pg_mbcliplen`) to keep all digits.
fn unique_rtable_name(base: &str, counter: u32) -> String {
    let suffix = format!("_{counter}");
    let max_prefix = NAMEDATALEN.saturating_sub(1 + suffix.len());
    let mut end = base.len().min(max_prefix);
    while end > 0 && !base.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{suffix}", &base[..end])
}

/// Whether `node` contains a displayed `Subquery Scan` reading `(level, rt)`.
fn has_subquery_scan_for(node: &PlanNode, level: u32, rt: u32) -> bool {
    if let NodeKind::Project(p) = &node.kind
        && matches!(p.shown, Some(ShownProject::Subquery { .. }))
            && p.scan.as_ref().is_some_and(|s| s.level == level && s.rt_index == rt)
        {
            return true;
        }
    node.children().into_iter().any(|child| has_subquery_scan_for(child, level, rt))
}

/// For a sub-partition `Append` whose `rels` was cleared (e.g., `partition_agg.rs` grouping over
/// an intermediate partitioned table like `pagg_tab_ml_p2` or `pagg_tab_ml_p3`), return the lowest
/// common ancestor RTE in `st.append_rels` if that ancestor is itself a non-root member. This
/// matches PG 18.7 `ExplainPreScanNode` adding `append->apprelids` to `rels_used`.
fn intermediate_append_parent(
    append_rels: &std::collections::BTreeMap<(u32, u32), crate::inherit::AppendRel>,
    node: &PlanNode,
) -> Option<u32> {
    if append_rels.is_empty() {
        return None;
    }
    let NodeKind::Append(a) = &node.kind else { return None };
    if !a.rels.is_empty() || a.partitionwise {
        return None;
    }
    let mut leaves = Vec::new();
    collect_scanned_entries(node, &mut leaves);
    if leaves.len() < 2 {
        return None;
    }
    let level = node.level;
    let mut common: Option<Vec<u32>> = None;
    for (leaf_level, leaf_rt) in leaves {
        if leaf_level != level {
            return None;
        }
        let mut chain = Vec::new();
        let mut cur = leaf_rt;
        while let Some(rel) = append_rels.get(&(level, cur)).filter(|rel| rel.parent != cur) {
            chain.push(rel.parent);
            cur = rel.parent;
        }
        if chain.is_empty() {
            return None;
        }
        common = match common {
            None => Some(chain),
            Some(prev) => Some(prev.into_iter().filter(|rt| chain.contains(rt)).collect()),
        };
    }
    let lca = common?.into_iter().next()?;
    append_rels.contains_key(&(level, lca)).then_some(lca)
}

fn collect_scanned_entries(node: &PlanNode, out: &mut Vec<(u32, u32)>) {
    if let Some(rt) = scanned_entry(node) {
        out.push((node.level, rt));
    }
    for child in node.children() {
        collect_scanned_entries(child, out);
    }
}

/// Collect sub-plan IDs referenced by `node`'s executable expressions (matching `explain_fmt::node_exprs`,
/// excluding `ExprKind::Grouping::exprs` which PG never executes or visits in `ExplainPreScanNode`) and
/// `Append::prune` init plans.
fn owned_exec_subplan_ids(node: &PlanNode, out: &mut Vec<u32>) {
    let mut exprs: Vec<&BoundExpr> = Vec::new();
    match &node.kind {
        NodeKind::Gather(_) => {}
        NodeKind::Result(n) => {
            exprs.extend(n.exprs.iter());
            exprs.extend(n.one_time_filter.iter());
        }
        NodeKind::SeqScan(n) => {
            exprs.extend(n.sample.iter().flat_map(|s| s.exprs()));
            exprs.extend(n.filter.iter());
        }
        NodeKind::IndexScan(n) => {
            for k in &n.bounds.eq {
                match k {
                    KeyEq::Value(e) | KeyEq::AnyOf(e) => exprs.push(e),
                    KeyEq::IsNull => {}
                }
            }
            if let Some(r) = &n.bounds.lower {
                exprs.push(&r.value);
            }
            if let Some(r) = &n.bounds.upper {
                exprs.push(&r.value);
            }
            exprs.extend(n.method.iter().flat_map(|m| m.values()));
            exprs.extend(n.index_cond.iter());
            exprs.extend(n.method.iter().flat_map(|m| &m.order_by));
            exprs.extend(n.filter.iter());
        }
        NodeKind::BitmapHeapScan(n) => {
            exprs.extend(n.recheck.iter());
            exprs.extend(n.filter.iter());
        }
        NodeKind::BitmapIndexScan(n) => {
            exprs.extend(n.probes.iter().filter_map(|p| p.test.value()));
            exprs.extend(n.bounds.iter().flat_map(|b| b.values()));
        }
        NodeKind::BitmapAnd(_) | NodeKind::BitmapOr(_) => {}
        NodeKind::ForeignScan(s) => exprs.extend(s.filter.iter()),
        NodeKind::VirtualScan(n) => {
            exprs.extend(n.sample.iter().flat_map(|s| s.exprs()));
            for (_, e) in &n.eq_filters {
                exprs.push(e);
            }
            exprs.extend(n.filter.iter());
        }
        NodeKind::ValuesScan(n) => {
            for row in &n.rows {
                exprs.extend(row.iter());
            }
            exprs.extend(n.filter.iter());
        }
        NodeKind::FunctionScan(n) => {
            for f in &n.funcs {
                exprs.push(&f.expr);
            }
            exprs.extend(n.filter.iter());
        }
        NodeKind::CteScan(n) => exprs.extend(n.filter.iter()),
        NodeKind::WorkTableScan(n) => exprs.extend(n.filter.iter()),
        NodeKind::TransitionScan(n) => exprs.extend(n.filter.iter()),
        NodeKind::Filter(n) => exprs.push(&n.predicate),
        NodeKind::BindCtes(n) => exprs.extend(n.binds.iter().flat_map(|b| &b.params)),
        NodeKind::Project(n) => exprs.extend(n.exprs.iter()),
        NodeKind::ProjectSet(n) => exprs.extend(n.exprs.iter()),
        NodeKind::NestedLoop(n) => {
            exprs.extend(n.inner_params.iter());
            exprs.extend(n.qual.iter());
        }
        NodeKind::HashJoin(n) => {
            exprs.extend(n.outer_keys.iter());
            exprs.extend(n.inner_keys.iter());
            exprs.extend(n.qual.iter());
        }
        NodeKind::MergeJoin(n) => {
            for k in n.left_keys.iter().chain(n.right_keys.iter()) {
                exprs.push(&k.expr);
            }
            exprs.extend(n.qual.iter());
        }
        NodeKind::Aggregate(n) => {
            exprs.extend(n.group_keys.iter());
            for a in &n.aggs {
                exprs.extend(a.args.iter());
                exprs.extend(a.direct_args.iter());
                exprs.extend(a.filter.iter());
                for s in &a.order_by {
                    exprs.push(&s.expr);
                }
            }
            exprs.extend(n.having.iter());
        }
        NodeKind::WindowAgg(n) => {
            exprs.extend(n.partition_by.iter());
            for s in &n.order_by {
                exprs.push(&s.expr);
            }
            for b in [&n.frame.start, &n.frame.end] {
                match b {
                    FrameBound::Preceding(e) | FrameBound::Following(e) => exprs.push(e),
                    FrameBound::UnboundedPreceding | FrameBound::CurrentRow | FrameBound::UnboundedFollowing => {}
                }
            }
            for f in &n.funcs {
                exprs.extend(f.args.iter());
                exprs.extend(f.filter.iter());
            }
            exprs.extend(n.run_condition.iter());
            exprs.extend(n.filter.iter());
        }
        NodeKind::Sort(n) => {
            for s in &n.keys {
                exprs.push(&s.expr);
            }
        }
        NodeKind::Limit(n) => {
            exprs.extend(n.count.iter());
            exprs.extend(n.offset.iter());
            for s in &n.ties_keys {
                exprs.push(&s.expr);
            }
        }
        NodeKind::ModifyTable(n) => {
            if let Some(ins) = &n.insert {
                for (_, e) in ins.defaults.iter().chain(ins.generated.iter()) {
                    exprs.push(e);
                }
                if let Some(cs) = &ins.on_conflict
                    && let ConflictPlanAction::DoUpdate { assignments, where_ } = &cs.action {
                        for (_, e) in assignments {
                            exprs.push(e);
                        }
                        exprs.extend(where_.iter());
                    }
            }
            if let Some(upd) = &n.update {
                for (_, e) in upd.assignments.iter().chain(upd.generated.iter()) {
                    exprs.push(e);
                }
            }
            exprs.extend(n.returning.iter());
            if let Some(mg) = &n.merge {
                exprs.extend(mg.on_condition.iter());
                for action in &mg.actions {
                    exprs.extend(action.condition.iter());
                    match &action.kind {
                        MergePlanActionKind::Update(u) => {
                            for (_, e) in u.assignments.iter().chain(&u.generated) {
                                exprs.push(e);
                            }
                        }
                        MergePlanActionKind::Insert { values, spec } => {
                            exprs.extend(values.iter());
                            for (_, e) in spec.defaults.iter().chain(&spec.generated) {
                                exprs.push(e);
                            }
                        }
                        _ => {}
                    }
                }
            }
            for (_, _, e) in &n.target.checks {
                exprs.push(e);
            }
            exprs.extend(n.target.wco.iter().map(|w| &w.expr));
        }
        NodeKind::Memoize(_)
        | NodeKind::Distinct(_)
        | NodeKind::SetOp(_)
        | NodeKind::Materialize(_)
        | NodeKind::LockRows(_) => {}
        NodeKind::Append(n) => {
            exprs.extend(n.merge.iter().map(|k| &k.expr));
            if let Some(prune) = &n.prune {
                prune.init_plans(out);
            }
        }
    }
    for e in exprs {
        e.walk(&mut |x: &BoundExpr| match &x.kind {
            ExprKind::Grouping(_) => false,
            ExprKind::SubPlan(sp) => {
                out.push(sp.plan_id);
                true
            }
            _ => true,
        });
    }
}

/// True when `node` (skipping unshown `Project` / `Filter` wrappers) is a `UNION ALL` `Append`
/// (empty `rels` or an empty setop level range table, not partitionwise, and without an intermediate
/// partitioned parent in `append_rels`).
fn is_union_all_append(
    range_names: &[Vec<(String, Vec<String>)>],
    append_rels: &BTreeMap<(u32, u32), crate::inherit::AppendRel>,
    mut node: &PlanNode,
) -> bool {
    loop {
        match &node.kind {
            NodeKind::Project(p) if p.shown.is_none() => node = &p.input,
            NodeKind::Filter(f) if !f.gate => node = &f.input,
            NodeKind::Append(a) => {
                return node_is_union_all_append(range_names, append_rels, node, a);
            }
            _ => return false,
        }
    }
}

fn node_is_union_all_append(
    range_names: &[Vec<(String, Vec<String>)>],
    append_rels: &BTreeMap<(u32, u32), crate::inherit::AppendRel>,
    node: &PlanNode,
    a: &crate::plan::AppendNode,
) -> bool {
    let empty_level = range_names.get(node.level as usize).is_some_and(Vec::is_empty);
    (a.rels.is_empty() || empty_level)
        && !a.partitionwise
        && intermediate_append_parent(append_rels, node).is_none()
}

/// True when `node` (skipping unshown `Project` / `Filter` wrappers) is a relation/partition `Append`
/// (non-empty `rels` on a non-empty level range table, or an intermediate partitioned parent in `append_rels`).
fn is_nested_rel_append(
    range_names: &[Vec<(String, Vec<String>)>],
    append_rels: &BTreeMap<(u32, u32), crate::inherit::AppendRel>,
    mut node: &PlanNode,
) -> bool {
    loop {
        match &node.kind {
            NodeKind::Project(p) if p.shown.is_none() => node = &p.input,
            NodeKind::Filter(f) if !f.gate => node = &f.input,
            NodeKind::Append(a) => {
                let empty_level = range_names.get(node.level as usize).is_some_and(Vec::is_empty);
                return (!a.rels.is_empty() && !empty_level)
                    || intermediate_append_parent(append_rels, node).is_some();
            }
            _ => return false,
        }
    }
}

fn insert_ordered(buckets: &mut Vec<(u32, BTreeSet<u32>)>, level: u32, iter: impl Iterator<Item = u32>) {
    if let Some((_, set)) = buckets.iter_mut().find(|(lvl, _)| *lvl == level) {
        set.extend(iter);
    } else {
        buckets.push((level, iter.collect()));
    }
}

struct NameCollector<'a, 'c> {
    st: &'a PlannerState<'c>,
    root_level: u32,
    root_entries: BTreeSet<u32>,
    primary: Vec<(u32, BTreeSet<u32>)>,
    union_all_primary: BTreeMap<u32, BTreeSet<u32>>,
    deferred: BTreeMap<u32, BTreeSet<u32>>,
    cte_entries: Vec<(u32, BTreeSet<u32>)>,
    subplan_entries: Vec<(u32, BTreeSet<u32>)>,
    pending_subplans: VecDeque<u32>,
    pending_ctes: VecDeque<u32>,
}

#[derive(Clone, Copy)]
enum Bucket {
    Primary,
    UnionAll,
    Deferred,
    Cte,
    SubPlan,
}

impl<'a, 'c> NameCollector<'a, 'c> {
    fn record(&mut self, level: u32, shown: impl IntoIterator<Item = u32>, bucket: Bucket) {
        let mut iter = shown.into_iter().peekable();
        if iter.peek().is_none() {
            return;
        }
        match bucket {
            Bucket::Primary if level == self.root_level => self.root_entries.extend(iter),
            Bucket::Primary => insert_ordered(&mut self.primary, level, iter),
            Bucket::UnionAll => self.union_all_primary.entry(level).or_default().extend(iter),
            Bucket::Deferred => self.deferred.entry(level).or_default().extend(iter),
            Bucket::Cte => insert_ordered(&mut self.cte_entries, level, iter),
            Bucket::SubPlan => insert_ordered(&mut self.subplan_entries, level, iter),
        }
    }

    fn walk(&mut self, node: &PlanNode, bucket: Bucket) {
        if let NodeKind::BindCtes(b) = &node.kind {
            self.pending_ctes.extend(b.binds.iter().map(|bind| bind.cte_id));
        }
        let mut subplans = Vec::new();
        owned_exec_subplan_ids(node, &mut subplans);
        self.pending_subplans.extend(subplans);

        // PG `flatten_simple_union_all` (`prepjointree.c:3097`) keeps the outer subquery RTE as the
        // flattened `Append`'s `apprelids`, so it consumes the base alias before the child scans.
        if let NodeKind::Project(p) = &node.kind
            && p.shown.is_none()
                && let Some(scan) = &p.scan
                && is_union_all_append(&self.st.range_names, &self.st.append_rels, &p.input)
            {
                self.record(scan.level, [scan.rt_index], bucket);
            }

        let mut level = node.level;
        let shown: Vec<u32> = match &node.kind {
            NodeKind::Append(a) => {
                if !a.rels.is_empty() {
                    a.rels.clone()
                } else if let Some(parent) = intermediate_append_parent(&self.st.append_rels, node) {
                    vec![parent]
                } else {
                    Vec::new()
                }
            }
            NodeKind::ModifyTable(m) => {
                // PG `ExplainPreScanNode` (`explain.c:1213-1222`): add `nominalRelation`, and when
                // `targetlist` (`RETURNING`) is non-empty, keep the first result relation even if
                // startup pruning removed its subplan (`partition_prune:4766,4779`).
                let (mut scanned, mut removed) = (Vec::new(), false);
                entries_below(node, &mut scanned, &mut removed);
                let first_ret = (!m.returning.is_empty())
                    .then(|| m.target.members.first().map(|mem| mem.rt))
                    .flatten();
                let members = m
                    .target
                    .members
                    .iter()
                    .map(|m| m.rt)
                    .filter(|rt| !removed || scanned.contains(rt) || first_ret == Some(*rt));
                members.chain([m.target.rt]).collect()
            }
            _ => named_entry(node)
                .map(|(of, rt)| {
                    level = of;
                    rt
                })
                .into_iter()
                .collect(),
        };
        self.record(level, shown, bucket);

        let union_all = matches!(&node.kind, NodeKind::Append(a) if node_is_union_all_append(&self.st.range_names, &self.st.append_rels, node, a));
        for child in node.children() {
            // In PG 18.7, flattened `UNION ALL` branches are expanded into `rtable` ahead of nested
            // relation `Append` branches (e.g. `partition_prune:2939,2986`: `ab_1..ab_9` before `ab_11..ab_13`).
            let child_bucket = match bucket {
                Bucket::Primary if union_all && is_nested_rel_append(&self.st.range_names, &self.st.append_rels, child) => {
                    Bucket::Deferred
                }
                Bucket::Primary if union_all => Bucket::UnionAll,
                Bucket::UnionAll
                    if matches!(&node.kind, NodeKind::Project(p) if matches!(p.shown, Some(ShownProject::Subquery { .. }))) =>
                {
                    Bucket::Deferred
                }
                other => other,
            };
            self.walk(child, child_bucket);
        }
    }
}

/// Collect executable subplan IDs and `BindCtes` CTE IDs reachable anywhere inside `node`.
fn collect_exec_refs(node: &PlanNode, subplans: &mut Vec<u32>, ctes: &mut Vec<u32>) {
    if let NodeKind::BindCtes(b) = &node.kind {
        ctes.extend(b.binds.iter().map(|bind| bind.cte_id));
    }
    owned_exec_subplan_ids(node, subplans);
    for child in node.children() {
        collect_exec_refs(child, subplans, ctes);
    }
}

/// Topmost non-member parent RTE of `rt` at `level`, or `rt` itself if not in `append_rels`.
pub(crate) fn top_append_parent(
    append_rels: &BTreeMap<(u32, u32), crate::inherit::AppendRel>,
    level: u32,
    mut rt: u32,
) -> u32 {
    while let Some(rel) = append_rels.get(&(level, rt)).filter(|rel| rel.parent != rt) {
        rt = rel.parent;
    }
    rt
}

/// Order range entries matching PG 18.7 `expand_inherited_rtentry`: original RTEs first in `rtable`
/// order, then expanded inheritance/partition children grouped by their topmost parent's `rtable`
/// position (preserving relative `rt` order within each inheritance tree, e.g. `pagg_tab_ml`).
fn rtable_explain_order(
    append_rels: &BTreeMap<(u32, u32), crate::inherit::AppendRel>,
    level: u32,
    entries: &BTreeSet<u32>,
) -> Vec<u32> {
    let mut ordered: Vec<u32> = entries.iter().copied().collect();
    if !append_rels.is_empty() && ordered.len() > 1 {
        ordered.sort_by_key(|&rt| {
            if append_rels.contains_key(&(level, rt)) {
                (1u8, top_append_parent(append_rels, level, rt), rt)
            } else {
                (0u8, rt, rt)
            }
        });
    }
    ordered
}

#[path = "explain_names_assign.rs"]
mod assign;
pub(crate) use assign::{name_ranges, stand_ins};

#[cfg(test)]
#[path = "explain_names_tests.rs"]
mod tests;
