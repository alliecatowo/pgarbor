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
    if let NodeKind::Project(p) = &node.kind {
        if matches!(p.shown, Some(ShownProject::Subquery { .. }))
            && p.scan.as_ref().is_some_and(|s| s.level == level && s.rt_index == rt)
        {
            return true;
        }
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
                if let Some(cs) = &ins.on_conflict {
                    if let ConflictPlanAction::DoUpdate { assignments, where_ } = &cs.action {
                        for (_, e) in assignments {
                            exprs.push(e);
                        }
                        exprs.extend(where_.iter());
                    }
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
    skip_append_rels: HashSet<*const PlanNode>,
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
        if let Some(app_ptr) = crate::parallel::will_push_partial_agg_into_append(self.st, node) {
            self.skip_append_rels.insert(app_ptr);
        }
        if let NodeKind::BindCtes(b) = &node.kind {
            self.pending_ctes.extend(b.binds.iter().map(|bind| bind.cte_id));
        }
        let mut subplans = Vec::new();
        owned_exec_subplan_ids(node, &mut subplans);
        self.pending_subplans.extend(subplans);

        // PG `flatten_simple_union_all` (`prepjointree.c:3097`) keeps the outer subquery RTE as the
        // flattened `Append`'s `apprelids`, so it consumes the base alias before the child scans.
        if let NodeKind::Project(p) = &node.kind {
            if p.shown.is_none()
                && let Some(scan) = &p.scan
                && is_union_all_append(&self.st.range_names, &self.st.append_rels, &p.input)
            {
                self.record(scan.level, [scan.rt_index], bucket);
            }
        }

        let mut level = node.level;
        let shown: Vec<u32> = match &node.kind {
            NodeKind::Append(a) => {
                if !a.rels.is_empty() {
                    if self.skip_append_rels.contains(&std::ptr::from_ref(node)) {
                        Vec::new()
                    } else {
                        a.rels.clone()
                    }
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

/// Give every range entry the plan shows a name of its own: the alias, or if an earlier entry has that, the alias with a
/// number. Entries are named in query-level (`rtable`) order, then by their place within the level.
pub(crate) fn name_ranges(st: &mut PlannerState<'_>, root: &mut PlanNode) {
    let root_level = root.level;
    let (root_entries, primary, union_all_primary, deferred, cte_entries, subplan_entries) = {
        let mut collector = NameCollector {
            st,
            skip_append_rels: HashSet::new(),
            root_level,
            root_entries: BTreeSet::new(),
            primary: Vec::new(),
            union_all_primary: BTreeMap::new(),
            deferred: BTreeMap::new(),
            cte_entries: Vec::new(),
            subplan_entries: Vec::new(),
            pending_subplans: VecDeque::new(),
            pending_ctes: VecDeque::new(),
        };
        collector.walk(root, Bucket::Primary);
        // Save main-query subplans so CTE bodies are drained first in FIFO order (matching PG 18.7
        // `planner.c:568-575`: `CTE x` claims bare `returning_e2` ahead of `SubPlan 2`/`SubPlan 3`
        // in `returning:1023`, while root-level `CTE Scan on test` stays ahead of `WorkTable Scan`).
        let root_subplans = std::mem::take(&mut collector.pending_subplans);
        collector.pending_ctes.extend(0..st.ctes.len() as u32);
        let mut visited_ctes = HashSet::new();
        let mut visited_subplans = HashSet::new();
        loop {
            let mut progressed = false;
            while let Some(cte_id) = collector.pending_ctes.pop_front() {
                let idx = cte_id as usize;
                if !visited_ctes.insert(idx) {
                    continue;
                }
                if let Some(cte) = st.ctes.get(idx) {
                    progressed = true;
                    match &cte.body {
                        CteBodyPlan::Query(n) | CteBodyPlan::Modify(n) => collector.walk(n, Bucket::Cte),
                        CteBodyPlan::Recursive { non_recursive, recursive, .. } => {
                            collector.walk(non_recursive, Bucket::Cte);
                            collector.walk(recursive, Bucket::Cte);
                        }
                    }
                }
            }
            while let Some(sub_id) = collector.pending_subplans.pop_front() {
                let idx = sub_id as usize;
                if !visited_subplans.insert(idx) {
                    continue;
                }
                if let Some(sub) = st.subplans.get(idx) {
                    progressed = true;
                    collector.walk(&sub.plan, Bucket::Cte);
                }
            }
            if !progressed {
                break;
            }
        }
        // Drain main-query subplans in ascending `sub_id` order (matching PG 18.7 `planner.c:572`
        // `glob->subplans` order: `InitPlan 2` (`sub_id = 1`) claims `r_1` ahead of `SubPlan 4`
        // (`sub_id = 3`) `r_2` in `merge:1844`, `InitPlan 1` ahead of `InitPlan 2` in
        // `rowsecurity_sje`, and `SubPlan 2` ahead of `SubPlan 3` in `returning:1023`), while
        // correlated subplans referenced only inside `GROUPING(...)` are never executed and
        // skipped (`groupingsets:2405,2455`).
        let mut reachable_subplans: BTreeSet<u32> = BTreeSet::new();
        let mut work: VecDeque<u32> = VecDeque::new();
        for (i, sub) in st.subplans.iter().enumerate() {
            if sub.n_params == 0 {
                work.push_back(i as u32);
            }
        }
        work.extend(root_subplans);
        loop {
            let mut progressed = false;
            while let Some(sub_id) = work.pop_front() {
                let idx = sub_id as usize;
                if visited_subplans.contains(&idx) || !reachable_subplans.insert(sub_id) {
                    continue;
                }
                if let Some(sub) = st.subplans.get(idx) {
                    let mut nested_subs = Vec::new();
                    let mut nested_ctes = Vec::new();
                    collect_exec_refs(&sub.plan, &mut nested_subs, &mut nested_ctes);
                    work.extend(nested_subs);
                    collector.pending_ctes.extend(nested_ctes);
                }
            }
            let mut ordered: Vec<u32> = std::mem::take(&mut reachable_subplans).into_iter().collect();
            ordered.sort_by_key(|&id| st.subplans.get(id as usize).map_or(id, |s| s.plan_num));
            for sub_id in ordered {
                let idx = sub_id as usize;
                if !visited_subplans.insert(idx) {
                    continue;
                }
                if let Some(sub) = st.subplans.get(idx) {
                    progressed = true;
                    collector.walk(&sub.plan, Bucket::SubPlan);
                }
            }
            while let Some(cte_id) = collector.pending_ctes.pop_front() {
                let idx = cte_id as usize;
                if !visited_ctes.insert(idx) {
                    continue;
                }
                if let Some(cte) = st.ctes.get(idx) {
                    progressed = true;
                    match &cte.body {
                        CteBodyPlan::Query(n) | CteBodyPlan::Modify(n) => collector.walk(n, Bucket::Cte),
                        CteBodyPlan::Recursive { non_recursive, recursive, .. } => {
                            collector.walk(non_recursive, Bucket::Cte);
                            collector.walk(recursive, Bucket::Cte);
                        }
                    }
                    work.extend(collector.pending_subplans.drain(..));
                }
            }
            if !progressed && work.is_empty() {
                break;
            }
        }
        (
            collector.root_entries,
            collector.primary,
            collector.union_all_primary,
            collector.deferred,
            collector.cte_entries,
            collector.subplan_entries,
        )
    };
    // How often a number was put behind each name.
    let mut names: HashMap<String, u32> = HashMap::new();
    let mut given: HashMap<(u32, u32), String> = HashMap::new();
    for (level, entries) in std::iter::once((root_level, root_entries))
        .chain(primary)
        .chain(union_all_primary)
        .chain(deferred)
        .chain(cte_entries)
        .chain(subplan_entries)
    {
        for rt in rtable_explain_order(&st.append_rels, level, &entries) {
            if given.contains_key(&(level, rt)) {
                continue;
            }
            let at = usize::try_from(rt).ok().and_then(|rt| rt.checked_sub(1));
            let Some((name, _)) = at.and_then(|at| st.range_names.get_mut(level as usize)?.get_mut(at)) else { continue };
            if name.is_empty() {
                continue;
            }
            if let Some(count) = names.get(name).copied() {
                let next = (count + 1..)
                    .find(|n| !names.contains_key(&unique_rtable_name(name, *n)))
                    .unwrap_or(count);
                let modname = unique_rtable_name(name, next);
                names.insert(name.clone(), next);
                *name = modname;
            }
            names.insert(name.clone(), 0);
            given.insert((level, rt), name.clone());
        }
    }
    each_node(st, root, &mut |node| {
        let level = node.level;
        if let NodeKind::ModifyTable(m) = &mut node.kind {
            let members = m.target.members.iter_mut().map(|m| (m.rt, &mut m.table.alias));
            for (rt, alias) in members.chain([(m.target.rt, &mut m.target.table.alias)]) {
                if let Some(name) = given.get(&(level, rt)) {
                    alias.clone_from(name);
                }
            }
            // When an updatable view expands to a `Subquery Scan` with the same `(level, rt)`
            // as the `ModifyTable` target, PostgreSQL assigns the nominal target its own RTE name
            // (`Update on rw_view1 rw_view1_1` above `Subquery Scan on rw_view1`).
            if has_subquery_scan_for(&m.input, level, m.target.rt) && !m.target.table.alias.is_empty() {
                let base = m.target.table.alias.clone();
                let count = names.get(&base).copied().unwrap_or(0);
                let next = (count + 1..)
                    .find(|n| !names.contains_key(&unique_rtable_name(&base, *n)))
                    .unwrap_or(count + 1);
                let modname = unique_rtable_name(&base, next);
                names.insert(base, next);
                names.insert(modname.clone(), 0);
                m.target.table.alias = modname;
            }
        }
        if let Some(name) = named_entry(node).and_then(|entry| given.get(&entry)) {
            if let Some(alias) = scan_alias(node) {
                alias.clone_from(name);
            }
            return;
        }
        // PG `ExplainPreScanNode` adds `scanrelid` even for zero-column tables (e.g. `onerow()`),
        // whose scans have empty `vars` so `scanned_entry` returns `None` (`join:4353`).
        let is_table_scan = matches!(
            node.kind,
            NodeKind::SeqScan(_)
                | NodeKind::IndexScan(_)
                | NodeKind::BitmapHeapScan(_)
                | NodeKind::ForeignScan(_)
                | NodeKind::VirtualScan(_)
        );
        if is_table_scan && let Some(alias) = scan_alias(node) && !alias.is_empty() {
            if let Some(count) = names.get(alias.as_str()).copied() {
                let next = (count + 1..)
                    .find(|n| !names.contains_key(&unique_rtable_name(alias, *n)))
                    .unwrap_or(count);
                let modname = unique_rtable_name(alias, next);
                names.insert(alias.clone(), next);
                *alias = modname;
            }
            names.insert(alias.clone(), 0);
        }
    });
    // PG 18.7 `flatten_simple_union_all` reserves `"*SELECT* 1"` on the parent `UNION ALL` `Append`
    // when its arms keep `Subquery Scan` wrappers for `WindowAgg` (`partition_prune:4955`:
    // `Subquery Scan on "*SELECT* 1_1"` and `Subquery Scan on "*SELECT* 2"`).
    let mut renamed_select1 = Vec::new();
    each_node(st, root, &mut |node| {
        let is_union_all_win = match &node.kind {
            NodeKind::Append(a) if a.rels.is_empty() && !a.partitionwise && a.children.len() >= 2 => {
                a.children.iter().any(|c| {
                    matches!(&c.kind, NodeKind::Project(p) if matches!(&p.shown, Some(ShownProject::Subquery { alias }) if alias == "*SELECT* 1") && contains_window_agg(&p.input))
                })
            }
            _ => false,
        };
        if is_union_all_win && let NodeKind::Append(a) = &mut node.kind {
            for child in &mut a.children {
                if let NodeKind::Project(p) = &mut child.kind
                    && let Some(ShownProject::Subquery { alias }) = &mut p.shown
                    && alias == "*SELECT* 1"
                {
                    *alias = "*SELECT* 1_1".to_string();
                    if let Some(scan) = &p.scan {
                        renamed_select1.push((scan.level, scan.rt_index));
                    }
                }
            }
        }
    });
    for (level, rt) in renamed_select1 {
        if let Some(at) = usize::try_from(rt).ok().and_then(|r| r.checked_sub(1))
            && let Some((name, _)) = st.range_names.get_mut(level as usize).and_then(|v| v.get_mut(at))
            && name == "*SELECT* 1"
        {
            *name = "*SELECT* 1_1".to_string();
        }
    }
}

fn contains_window_agg(node: &PlanNode) -> bool {
    let mut cur = node;
    loop {
        match &cur.kind {
            NodeKind::WindowAgg(_) => return true,
            NodeKind::Project(p) if p.shown.is_none() => cur = &p.input,
            NodeKind::Filter(f) if !f.gate => cur = &f.input,
            NodeKind::BindCtes(b) => cur = &b.input,
            _ => return false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::unique_rtable_name;

    #[test]
    fn unique_rtable_name_respects_namedatalen_and_utf8() {
        let max_ascii = "x".repeat(63);
        let dedup1 = unique_rtable_name(&max_ascii, 1);
        assert_eq!(dedup1.len(), 63);
        assert_eq!(dedup1, format!("{}_1", "x".repeat(61)));
        let dedup10 = unique_rtable_name(&max_ascii, 10);
        assert_eq!(dedup10.len(), 63);
        assert_eq!(dedup10, format!("{}_10", "x".repeat(60)));
        assert_eq!(unique_rtable_name("t", 1), "t_1");
        let utf8 = format!("{}\u{00e9}", "a".repeat(60));
        let dedup_utf8 = unique_rtable_name(&utf8, 1);
        assert!(dedup_utf8.len() < 64);
        assert!(dedup_utf8.ends_with("_1"));
        assert_eq!(dedup_utf8, format!("{}_1", "a".repeat(60)));
    }

    #[test]
    fn multilevel_partition_sub_append_counts_intermediate_parents() {
        use crate::context::{PlanContext, PlanOptions};
        use crate::inherit::AppendRel;
        use crate::plan::{AggSplit, AggStrategy, AggregateNode, AppendNode, GatherNode, SeqScan};
        use pgarbor_catalog::testing;
        use pgarbor_types::TypeId;

        let (_kv, env) = testing::bootstrapped().expect("bootstrapped");
        let opts = PlanOptions {
            for_explain: true,
            enable_partitionwise_aggregate: true,
            ..PlanOptions::default()
        };
        let ctx = PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: opts,
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let mut st = super::PlannerState::new(&ctx);
        st.range_names.push(vec![
            ("pagg_tab_ml".into(), vec!["a".into()]),
            ("pagg_tab_ml".into(), vec!["a".into()]),
            ("pagg_tab_ml".into(), vec!["a".into()]),
            ("pagg_tab_ml".into(), vec!["a".into()]),
            ("pagg_tab_ml".into(), vec!["a".into()]),
            ("pagg_tab_ml".into(), vec!["a".into()]),
            ("pagg_tab_ml".into(), vec!["a".into()]),
            ("pagg_tab_ml".into(), vec!["a".into()]),
        ]);
        // root=1, p1=2, p2=3, p2_s1=4, p2_s2=5, p3=6, p3_s1=7, p3_s2=8
        for (child, parent, oid) in [(2, 1, 12), (3, 1, 13), (4, 3, 14), (5, 3, 15), (6, 1, 16), (7, 6, 17), (8, 6, 18)] {
            st.append_rels.insert((0, child), AppendRel { parent, table: oid });
        }
        let leaf = |rt: u32, oid: u32, name: &str| {
            let mut n = super::PlanNode::new(
                super::NodeKind::SeqScan(SeqScan {
                    table: super::TableRef {
                        oid,
                        schema: "public".into(),
                        name: name.into(),
                        alias: "pagg_tab_ml".into(),
                        ncols: 1,
                        col_types: vec![TypeId::INT4],
                        check_as: None,
                        select_cols: Vec::new(),
                        select_acl: None,
                    },
                    filter: None,
                    with_rowid: false,
                    system: Vec::new(),
                    needed: Vec::new(),
                    sample: None,
                    tid: None,
                }),
                Vec::new(),
            );
            n.vars.push(pgarbor_sql::ir::BoundExpr::column(0, rt, 1, TypeId::INT4));
            n
        };
        let sub_append = |c1, c2| {
            super::PlanNode::new(
                super::NodeKind::Append(AppendNode { children: vec![c1, c2], ..AppendNode::default() }),
                Vec::new(),
            )
        };
        let mut root = super::PlanNode::new(
            super::NodeKind::Append(AppendNode {
                children: vec![
                    leaf(2, 12, "pagg_tab_ml_p1"),
                    sub_append(leaf(7, 17, "pagg_tab_ml_p3_s1"), leaf(8, 18, "pagg_tab_ml_p3_s2")),
                    sub_append(leaf(4, 14, "pagg_tab_ml_p2_s1"), leaf(5, 15, "pagg_tab_ml_p2_s2")),
                ],
                partitionwise: true,
                ..AppendNode::default()
            }),
            Vec::new(),
        );
        super::name_ranges(&mut st, &mut root);
        let super::NodeKind::Append(top) = &root.kind else { unreachable!() };
        let super::NodeKind::SeqScan(p1) = &top.children[0].kind else { unreachable!() };
        let super::NodeKind::Append(p3) = &top.children[1].kind else { unreachable!() };
        let super::NodeKind::Append(p2) = &top.children[2].kind else { unreachable!() };
        let super::NodeKind::SeqScan(p3_s1) = &p3.children[0].kind else { unreachable!() };
        let super::NodeKind::SeqScan(p3_s2) = &p3.children[1].kind else { unreachable!() };
        let super::NodeKind::SeqScan(p2_s1) = &p2.children[0].kind else { unreachable!() };
        let super::NodeKind::SeqScan(p2_s2) = &p2.children[1].kind else { unreachable!() };
        assert_eq!(p1.table.alias, "pagg_tab_ml");
        assert_eq!(p2_s1.table.alias, "pagg_tab_ml_2");
        assert_eq!(p2_s2.table.alias, "pagg_tab_ml_3");
        assert_eq!(p3_s1.table.alias, "pagg_tab_ml_5");
        assert_eq!(p3_s2.table.alias, "pagg_tab_ml_6");

        // Flat Append under Gather -> Partial HashAggregate drops root RTE alias so p1 stays unsuffixed.
        st.range_names[0] = vec![
            ("pagg_tab_para".into(), vec!["x".into()]),
            ("pagg_tab_para".into(), vec!["x".into()]),
            ("pagg_tab_para".into(), vec!["x".into()]),
        ];
        st.append_rels.clear();
        let flat = super::PlanNode::new(
            super::NodeKind::Append(AppendNode {
                children: vec![
                    leaf(2, 22, "pagg_tab_para_p1"),
                    leaf(3, 23, "pagg_tab_para_p2"),
                ],
                rels: vec![1],
                ..AppendNode::default()
            }),
            Vec::new(),
        );
        let partial = super::PlanNode::new(
            super::NodeKind::Aggregate(Box::new(AggregateNode {
                strategy: AggStrategy::Hashed,
                input: flat,
                group_keys: vec![pgarbor_sql::ir::BoundExpr::column(0, 1, 1, TypeId::INT4)],
                aggs: Vec::new(),
                grouping_sets: None,
                expected_groups: Vec::new(),
                having: None,
                split: AggSplit::Partial,
                rollups: Vec::new(),
                dependent: Vec::new(),
                key_order: Vec::new(),
            })),
            Vec::new(),
        );
        let mut gather = super::PlanNode::new(
            super::NodeKind::Gather(Box::new(GatherNode {
                input: partial,
                workers: 2,
                single_copy: false,
                merge: Vec::new(),
                hidden: false,
                serial: Vec::new(),
                append_aware: true,
            })),
            Vec::new(),
        );
        super::name_ranges(&mut st, &mut gather);
        let super::NodeKind::Gather(g) = &gather.kind else { unreachable!() };
        let super::NodeKind::Aggregate(a) = &g.input.kind else { unreachable!() };
        let super::NodeKind::Append(app) = &a.input.kind else { unreachable!() };
        let super::NodeKind::SeqScan(q1) = &app.children[0].kind else { unreachable!() };
        let super::NodeKind::SeqScan(q2) = &app.children[1].kind else { unreachable!() };
        assert_eq!(q1.table.alias, "pagg_tab_para");
        assert_eq!(q2.table.alias, "pagg_tab_para_1");
    }

    #[test]
    fn rtable_order_grouping_union_all_and_partitioned_update_stand_ins() {
        use crate::context::{PlanContext, PlanOptions};
        use crate::explain_fmt::{render, ExplainSession};
        use pgarbor_catalog::testing;
        use pgarbor_sql::ir::{ExplainFormat, ExplainOptions};

        let (mut kv, mut env) = testing::bootstrapped().expect("bootstrapped");
        for ddl in [
            "create table ec1 (f1 int4 primary key, f2 int4, ff int8)",
            "create index ec1_expr1 on ec1 ((ff + 1))",
            "create index ec1_expr2 on ec1 ((ff + 2 + 1))",
            "create index ec1_expr3 on ec1 ((ff + 3 + 1))",
            "create index ec1_expr4 on ec1 ((ff + 4))",
            "create table gstest5 (id integer primary key, v integer)",
            "create table ab (a int not null, b int not null) partition by list (a)",
            "create table ab_a1 partition of ab for values in (1) partition by list (b)",
            "create table ab_a1_b1 partition of ab_a1 for values in (1)",
            "create table ab_a1_b2 partition of ab_a1 for values in (2)",
            "create table ab_a1_b3 partition of ab_a1 for values in (3)",
            "create table ab_a2 partition of ab for values in (2) partition by list (b)",
            "create table ab_a2_b1 partition of ab_a2 for values in (1)",
            "create table ab_a2_b2 partition of ab_a2 for values in (2)",
            "create table ab_a2_b3 partition of ab_a2 for values in (3)",
            "create table ab_a3 partition of ab for values in (3) partition by list (b)",
            "create table ab_a3_b1 partition of ab_a3 for values in (1)",
            "create table ab_a3_b2 partition of ab_a3 for values in (2)",
            "create table ab_a3_b3 partition of ab_a3 for values in (3)",
            "create index on ab (a)",
            "create table xy_1 (x int, y int)",
            "create table int4_tbl (f1 int4)",
            "create table inhpar (f1 int primary key, f2 name) partition by range (f1)",
            "create table inhcld1 partition of inhpar for values from (1) to (5)",
            "create table inhcld2 partition of inhpar for values from (5) to (100)",
        ] {
            let raw = pgarbor_sql::parse_one(ddl).expect("parse ddl");
            let bctx = pgarbor_sql::BindContext {
                env: &env,
                session: pgarbor_sql::BindSession { database: "postgres".into() },
                io_config: pgarbor_types::IoConfig::default(),
                statement_timestamp: 0,
                declared_params: Vec::new(),
                transform_null_equals: false,
            };
            let bound = pgarbor_sql::bind(&raw, &bctx).expect("bind ddl");
            let (_, next) = testing::run(&mut kv, &env, |t| match &bound.statement {
                pgarbor_sql::ir::BoundStatement::CreateTable(s) => t.create_table(s).map(|_| ()),
                pgarbor_sql::ir::BoundStatement::CreateIndex(s) => t.create_index(s).map(|_| ()),
                _ => Ok(()),
            })
            .expect("ddl");
            env = next;
        }
        let explain = |sql: &str, verbose: bool, tweak: &dyn Fn(&mut PlanOptions)| -> String {
            let raw = pgarbor_sql::parse_one(sql).expect("parse");
            let bctx = pgarbor_sql::BindContext {
                env: &env,
                session: pgarbor_sql::BindSession { database: "postgres".into() },
                io_config: pgarbor_types::IoConfig::default(),
                statement_timestamp: 0,
                declared_params: Vec::new(),
                transform_null_equals: false,
            };
            let bound = pgarbor_sql::bind(&raw, &bctx).expect("bind");
            let mut options = PlanOptions {
                for_explain: true,
                verbose,
                ..PlanOptions::default()
            };
            tweak(&mut options);
            let ctx = PlanContext {
                env: &env,
                param_types: Vec::new(),
                param_values: None,
                options,
                rows_written: None,
                notices: Default::default(),
                functions: Default::default(),
            };
            let plan = crate::plan(&bound.statement, &ctx).expect("plan");
            let opts = ExplainOptions {
                format: ExplainFormat::Text,
                costs: false,
                verbose,
                ..ExplainOptions::default()
            };
            render(&plan, &opts, &ExplainSession::default()).expect("render").join("\n")
        };

        // 1. equivclass:307 & 369: base ec1 keeps bare alias; union children take _1.._3, _4.._6.
        let ec307 = explain(
            "select * from ec1, \
             (select ff + 1 as x from (select ff + 2 as ff from ec1 union all select ff + 3 as ff from ec1) ss0 \
              union all select ff + 4 as x from ec1) as ss1, \
             (select ff + 1 as x from (select ff + 2 as ff from ec1 union all select ff + 3 as ff from ec1) ss0 \
              union all select ff + 4 as x from ec1) as ss2 \
             where ss1.x = ec1.f1 and ss1.x = ss2.x and ec1.ff = 42::int8",
            false,
            &|o| {
                o.enable_hashjoin = false;
                o.enable_nestloop = false;
                o.enable_mergejoin = true;
            },
        );
        assert!(ec307.contains("on ec1\n") || ec307.ends_with("on ec1"), "ec307:\n{ec307}");
        assert!(ec307.contains("ec1_expr2 on ec1 ec1_1"), "ec307:\n{ec307}");
        assert!(ec307.contains("ec1_expr3 on ec1 ec1_2"), "ec307:\n{ec307}");
        assert!(ec307.contains("ec1_expr4 on ec1 ec1_3"), "ec307:\n{ec307}");
        assert!(ec307.contains("ec1_expr2 on ec1 ec1_4"), "ec307:\n{ec307}");
        assert!(ec307.contains("ec1_expr3 on ec1 ec1_5"), "ec307:\n{ec307}");
        assert!(ec307.contains("ec1_expr4 on ec1 ec1_6"), "ec307:\n{ec307}");
        assert!(!ec307.contains("Seq Scan on ec1 ec1_6"), "base ec1 should not be ec1_6:\n{ec307}");
        assert!(!ec307.contains("ec1_pkey on ec1 ec1_6"), "base ec1 should not be ec1_6:\n{ec307}");

        let ec369 = explain(
            "select * from ec1, \
             (select ff + 1 as x from (select ff + 2 as ff from ec1 union all select ff + 3 as ff from ec1) ss0 \
              union all select ff + 4 as x from ec1) as ss1 \
             where ss1.x = ec1.f1 and ec1.ff = 42::int8",
            false,
            &|o| {
                o.enable_hashjoin = false;
                o.enable_nestloop = false;
                o.enable_mergejoin = true;
            },
        );
        assert!(ec369.contains("on ec1 ec1_1"), "ec369:\n{ec369}");
        assert!(ec369.contains("on ec1 ec1_2"), "ec369:\n{ec369}");
        assert!(ec369.contains("on ec1 ec1_3"), "ec369:\n{ec369}");
        assert!(ec369.contains("Seq Scan on ec1\n") || ec369.contains("Index Scan using ec1_pkey on ec1\n"), "ec369:\n{ec369}");

        // 2. groupingsets:2405 & 2455: SubPlan 3 keeps bare t2 (GROUPING() subplans do not consume t2/t2_1).
        let gs = explain(
            "select grouping((select t1.v from gstest5 t2 where id = t1.id)), \
             (select t1.v from gstest5 t2 where id = t1.id) as s \
             from gstest5 t1 group by grouping sets(v, s) \
             order by case when grouping((select t1.v from gstest5 t2 where id = t1.id)) = 0 \
             then (select t1.v from gstest5 t2 where id = t1.id) else null end nulls first",
            true,
            &|_| {},
        );
        assert!(gs.contains("gstest5 t2\n"), "gs:\n{gs}");
        assert!(gs.contains("t2.id = t1.id"), "gs:\n{gs}");
        assert!(!gs.contains("t2_2"), "gs:\n{gs}");

        // 3. partition_prune:2939, 2986, 3045: outer subquery RTE claims bare ab; flattened leaves precede nested Append.
        let pp2939 = explain(
            "select * from (select * from ab where a = 1 union all select * from ab) ab where b = (select 1)",
            false,
            &|_| {},
        );
        assert!(pp2939.contains("ab_a1_b1 ab_11"), "pp2939:\n{pp2939}");
        assert!(pp2939.contains("ab_a1_b2 ab_12"), "pp2939:\n{pp2939}");
        assert!(pp2939.contains("ab_a1_b3 ab_13"), "pp2939:\n{pp2939}");
        assert!(pp2939.contains("Seq Scan on ab_a1_b1 ab_1"), "pp2939:\n{pp2939}");
        assert!(pp2939.contains("Seq Scan on ab_a3_b3 ab_9"), "pp2939:\n{pp2939}");

        let pp2986 = explain(
            "select * from (select * from ab where a = 1 union all (values(10,5)) union all select * from ab) ab where b = (select 1)",
            false,
            &|_| {},
        );
        assert!(pp2986.contains("ab_a1_b1 ab_11"), "pp2986:\n{pp2986}");
        assert!(pp2986.contains("Seq Scan on ab_a1_b1 ab_1"), "pp2986:\n{pp2986}");
        assert!(pp2986.contains("Seq Scan on ab_a3_b3 ab_9"), "pp2986:\n{pp2986}");

        let pp3045 = explain(
            "select * from (select tableoid::regclass,a,b from ab union all select tableoid::regclass,x,y from xy_1 union all select tableoid::regclass,a,b from ab) ab where a = 1 and b = (select -10)",
            false,
            &|o| {
                o.enable_bitmapscan = false;
                o.enable_indexscan = false;
            },
        );
        assert!(pp3045.contains("Seq Scan on ab_a1_b1 ab_1"), "pp3045:\n{pp3045}");
        assert!(pp3045.contains("Seq Scan on ab_a1_b3 ab_3"), "pp3045:\n{pp3045}");
        assert!(pp3045.contains("Seq Scan on xy_1"), "pp3045:\n{pp3045}");
        assert!(pp3045.contains("Seq Scan on ab_a1_b1 ab_4"), "pp3045:\n{pp3045}");
        assert!(pp3045.contains("Seq Scan on ab_a1_b3 ab_6"), "pp3045:\n{pp3045}");

        // 4. inherit:2088: partitioned UPDATE assignment SubPlan 1 resolves parent i to first child i_1.
        let inh = explain(
            "update inhpar i set (f1, f2) = (select i.f1, i.f2 || '-' from int4_tbl limit 1)",
            true,
            &|_| {},
        );
        assert!(inh.contains("Output: (i_1.f1), (((i_1.f2)::text || '-'::text))"), "inh:\n{inh}");
        assert!(inh.contains("Output: i_1.f1, ((i_1.f2)::text || '-'::text)"), "inh:\n{inh}");
    }

    #[test]
    fn nonpushed_full_partial_agg_keeps_parent_alias_and_returning_keeps_first_member() {
        use crate::context::{PlanContext, PlanOptions};
        use crate::explain_fmt::{render, ExplainSession};
        use pgarbor_catalog::testing;
        use pgarbor_sql::ir::{ExplainFormat, ExplainOptions};

        let (mut kv, mut env) = testing::bootstrapped().expect("bootstrapped");
        for ddl in [
            "create table pagg_u (x int, y int) partition by range (x)",
            "create table pagg_u_p1 partition of pagg_u for values from (0) to (10) with (parallel_workers = 0)",
            "create table pagg_u_p2 partition of pagg_u for values from (10) to (20) with (parallel_workers = 0)",
            "create table pagg_u_p3 partition of pagg_u for values from (20) to (30) with (parallel_workers = 0)",
            "create table p_ret (a int, b text) partition by list (a)",
            "create table p_ret_1 partition of p_ret for values in (1)",
            "create table p_ret_2 partition of p_ret for values in (2)",
            "create table w_t (a int)",
        ] {
            let raw = pgarbor_sql::parse_one(ddl).expect("parse ddl");
            let bctx = pgarbor_sql::BindContext {
                env: &env,
                session: pgarbor_sql::BindSession { database: "postgres".into() },
                io_config: pgarbor_types::IoConfig::default(),
                statement_timestamp: 0,
                declared_params: Vec::new(),
                transform_null_equals: false,
            };
            let bound = pgarbor_sql::bind(&raw, &bctx).expect("bind ddl");
            let (_, next) = testing::run(&mut kv, &env, |t| match &bound.statement {
                pgarbor_sql::ir::BoundStatement::CreateTable(s) => t.create_table(s).map(|_| ()),
                _ => Ok(()),
            })
            .expect("ddl");
            env = next;
        }
        let explain = |sql: &str, params: Vec<(pgarbor_types::Datum, pgarbor_types::TypeId)>, verbose: bool, p_opts: &dyn Fn(&mut PlanOptions)| -> String {
            let param_vals: Vec<pgarbor_types::Datum> = params.iter().map(|(d, _)| d.clone()).collect();
            let param_types: Vec<pgarbor_types::TypeId> = params.iter().map(|(_, t)| *t).collect();
            let raw = pgarbor_sql::parse_one(sql).expect("parse");
            let bctx = pgarbor_sql::BindContext {
                env: &env,
                session: pgarbor_sql::BindSession { database: "postgres".into() },
                io_config: pgarbor_types::IoConfig::default(),
                statement_timestamp: 0,
                declared_params: param_types.clone(),
                transform_null_equals: false,
            };
            let bound = pgarbor_sql::bind(&raw, &bctx).expect("bind");
            let mut options = PlanOptions {
                for_explain: true,
                verbose,
                start_params: (!param_vals.is_empty()).then_some(param_vals),
                ..PlanOptions::default()
            };
            p_opts(&mut options);
            let ctx = PlanContext {
                env: &env,
                param_types,
                param_values: None,
                options,
                rows_written: None,
                notices: Default::default(),
                functions: Default::default(),
            };
            let plan = crate::plan(&bound.statement, &ctx).expect("plan");
            let opts = ExplainOptions {
                format: ExplainFormat::Text,
                costs: false,
                verbose,
                ..ExplainOptions::default()
            };
            render(&plan, &opts, &ExplainSession::default()).expect("render").join("\n")
        };

        // 1. Non-pushed Partial HashAggregate keeps root RTE pagg_u so children are pagg_u_1..3.
        let pagg = explain(
            "select x, sum(y) from pagg_u group by x",
            Vec::new(),
            false,
            &|o| {
                o.enable_partitionwise_aggregate = true;
                o.parallel.workers_per_gather = 2;
                o.parallel.setup_cost = 0.0;
                o.parallel.tuple_cost = 0.0;
                o.parallel.min_table_scan_pages = 0.0;
            },
        );
        assert!(pagg.contains("pagg_u_p1 pagg_u_1"), "pagg:\n{pagg}");
        assert!(pagg.contains("pagg_u_p2 pagg_u_2"), "pagg:\n{pagg}");
        assert!(pagg.contains("pagg_u_p3 pagg_u_3"), "pagg:\n{pagg}");

        // 2. Pruned UPDATE ... RETURNING keeps first member p_ret_1 so p_ret_2 stays bare and all-pruned outputs p_ret_1.
        let upd2 = explain(
            "update p_ret set b = $2 where a = $1 returning *",
            vec![
                (pgarbor_types::Datum::Int4(2), pgarbor_types::TypeId::INT4),
                (pgarbor_types::Datum::Text("x".into()), pgarbor_types::TypeId::TEXT),
            ],
            true,
            &|_| {},
        );
        assert!(upd2.contains("Output: p_ret_1.a, p_ret_1.b"), "upd2:\n{upd2}");
        assert!(upd2.contains("Update on public.p_ret_2\n"), "upd2:\n{upd2}");
        assert!(upd2.contains("Seq Scan on public.p_ret_2\n"), "upd2:\n{upd2}");

        let upd3 = explain(
            "update p_ret set b = $2 where a = $1 returning *",
            vec![
                (pgarbor_types::Datum::Int4(3), pgarbor_types::TypeId::INT4),
                (pgarbor_types::Datum::Text("x".into()), pgarbor_types::TypeId::TEXT),
            ],
            true,
            &|_| {},
        );
        assert!(upd3.contains("Output: p_ret_1.a, p_ret_1.b"), "upd3:\n{upd3}");
        assert!(upd3.contains("Subplans Removed: 2"), "upd3:\n{upd3}");

        // 3. UNION ALL of WindowAgg arms keeps Subquery Scan on "*SELECT* 1_1" and "*SELECT* 2".
        let win_u = explain(
            "select min(a) over (partition by a order by a) from w_t union all select min(a) over (partition by a order by a) from w_t",
            Vec::new(),
            true,
            &|_| {},
        );
        assert!(win_u.contains("Subquery Scan on \"*SELECT* 1_1\""), "win_u:\n{win_u}");
        assert!(win_u.contains("Output: \"*SELECT* 1_1\".min"), "win_u:\n{win_u}");
        assert!(win_u.contains("Subquery Scan on \"*SELECT* 2\""), "win_u:\n{win_u}");
        assert!(win_u.contains("Output: \"*SELECT* 2\".min"), "win_u:\n{win_u}");
    }

    #[test]
    fn wave14_14b_subplan_id_order_and_rtable_parent_order() {
        use crate::context::{PlanContext, PlanOptions};
        use crate::explain_fmt::{render, ExplainSession};
        use crate::inherit::AppendRel;
        use pgarbor_catalog::testing;
        use pgarbor_sql::ir::{ExplainFormat, ExplainOptions};

        // 1. rtable_explain_order keeps original RTEs first, then children ordered by topmost parent
        // (so OLD child rt=4 of parent rt=1 precedes UPDATE target child rt=3 of parent rt=2,
        // while pagg_tab_ml single-tree children keep their exact relative order).
        let mut append_rels = std::collections::BTreeMap::new();
        append_rels.insert((0, 3), AppendRel { parent: 2, table: 100 });
        append_rels.insert((0, 4), AppendRel { parent: 1, table: 100 });
        let entries: std::collections::BTreeSet<u32> = [2, 3, 4].into_iter().collect();
        assert_eq!(super::rtable_explain_order(&append_rels, 0, &entries), vec![2, 4, 3]);

        // 2. merge:1844 drains reachable subplans in ascending sub_id order so InitPlan 2 claims r_1
        // ahead of SubPlan 4's r_2.
        let (mut kv, mut env) = testing::bootstrapped().expect("bootstrapped");
        for ddl in [
            "create table src (a int, b int, c int, d int)",
            "create table tgt (a int, b int, c int, d int)",
            "create table ref (ab int, cd int)",
        ] {
            let raw = pgarbor_sql::parse_one(ddl).expect("parse ddl");
            let bctx = pgarbor_sql::BindContext {
                env: &env,
                session: pgarbor_sql::BindSession { database: "postgres".into() },
                io_config: pgarbor_types::IoConfig::default(),
                statement_timestamp: 0,
                declared_params: Vec::new(),
                transform_null_equals: false,
            };
            let bound = pgarbor_sql::bind(&raw, &bctx).expect("bind ddl");
            let (_, next) = testing::run(&mut kv, &env, |t| match &bound.statement {
                pgarbor_sql::ir::BoundStatement::CreateTable(s) => t.create_table(s).map(|_| ()),
                _ => Ok(()),
            })
            .expect("ddl");
            env = next;
        }
        let sql = "merge into tgt t \
            using (select *, (select count(*) from ref r where r.ab = s.a + s.b and r.cd = s.c - s.d) cnt from src s) s \
            on t.a = s.a and t.b < s.cnt \
            when matched and t.c > s.cnt then update set (b, c) = (select s.b, s.cnt)";
        let raw = pgarbor_sql::parse_one(sql).expect("parse");
        let bctx = pgarbor_sql::BindContext {
            env: &env,
            session: pgarbor_sql::BindSession { database: "postgres".into() },
            io_config: pgarbor_types::IoConfig::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        let bound = pgarbor_sql::bind(&raw, &bctx).expect("bind");
        let ctx = PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: PlanOptions { for_explain: true, verbose: true, ..PlanOptions::default() },
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let plan = crate::plan(&bound.statement, &ctx).expect("plan");
        let opts = ExplainOptions {
            format: ExplainFormat::Text,
            costs: false,
            verbose: true,
            ..ExplainOptions::default()
        };
        let text = render(&plan, &opts, &ExplainSession::default()).expect("render").join("\n");
        let sp4_pos = text.find("SubPlan 4").expect("SubPlan 4");
        let ip2_pos = text.find("InitPlan 2").expect("InitPlan 2");
        assert!(text[sp4_pos..ip2_pos].contains("Seq Scan on public.ref r_2"), "merge:1844 SubPlan 4:\n{text}");
        assert!(text[ip2_pos..].contains("Seq Scan on public.ref r_1"), "merge:1844 InitPlan 2:\n{text}");
    }
}

/// By query level and range entry of an inheritance parent: the entry whose name stands for it in the expressions of
/// `node`. PG resolves a variable of an `Append` to the first of its inputs, and that to the parent again if the `Append`
/// has the rows of the parent.
pub(crate) fn stand_ins(st: &PlannerState<'_>, node: &PlanNode) -> HashMap<(u32, u32), u32> {
    if st.append_rels.is_empty() {
        return HashMap::new();
    }
    // For a partitioned `ModifyTable` (no `Result` wrapper above `Append`), PG attaches assignment
    // sub-plans to the first partition scan, so parent RTE Vars resolve to that first child (`inherit:2088`).
    if let NodeKind::ModifyTable(m) = &node.kind {
        let mut input = &m.input;
        while let NodeKind::Project(p) = &input.kind
            && p.shown.is_none()
        {
            input = &p.input;
        }
        if let NodeKind::Append(a) = &input.kind {
            if !m.returning.is_empty()
                && let Some(first) = m.target.members.first()
            {
                let mut out = HashMap::new();
                let mut rt = first.rt;
                while let Some(rel) = st.append_rels.get(&(node.level, rt)).filter(|rel| rel.parent != rt) {
                    rt = rel.parent;
                    out.insert((node.level, rt), first.rt);
                }
                if !out.is_empty() {
                    return out;
                }
            }
            return a.children.first().map(|child| collect(st, child)).unwrap_or_default();
        }
    }
    collect(st, node)
}

/// The parent of entry `rt` that is no member itself, or `rt`.
fn topmost(st: &PlannerState<'_>, level: u32, mut rt: u32) -> u32 {
    while let Some(rel) = st.append_rels.get(&(level, rt)).filter(|rel| rel.parent != rt) {
        rt = rel.parent;
    }
    rt
}

fn collect(st: &PlannerState<'_>, node: &PlanNode) -> HashMap<(u32, u32), u32> {
    let mut out = HashMap::new();
    if let Some(leaf) = scanned_entry(node) {
        let mut rt = leaf;
        while let Some(rel) = st.append_rels.get(&(node.level, rt)).filter(|rel| rel.parent != rt) {
            rt = rel.parent;
            out.insert((node.level, rt), leaf);
        }
        return out;
    }
    if let NodeKind::Append(a) = &node.kind {
        out = a.children.first().map(|child| collect(st, child)).unwrap_or_default();
        for ((level, _), shown) in &mut out {
            let top = topmost(st, *level, *shown);
            if a.rels.contains(&top) {
                *shown = top;
            }
        }
        return out;
    }
    for child in node.children() {
        for (parent, shown) in collect(st, child) {
            out.entry(parent).or_insert(shown);
        }
    }
    out
}
