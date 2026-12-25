//! The names EXPLAIN gives to the tables of a plan (PG `select_rtable_names_for_explain`, `ruleutils.c`
//! `set_rtable_names`), and which member of an inheritance tree stands for its parent in an expression.
use std::collections::{BTreeSet, HashMap, HashSet};

use pgarbor_sql::ir::{BoundExpr, ExprKind};

use crate::context::PlannerState;
use crate::explain::each_node;
use crate::plan::{AggSplit, AggStrategy, NodeKind, PlanNode, ShownProject, TableRef};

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

/// If `node` is a `Gather` whose `Partial HashAggregate` over `Append` will be pushed down by
/// `parallel::push_partial_agg_into_append` (which clears `Append::rels`), return the `Append`
/// pointer so its root RTE does not consume the un-suffixed alias.
fn pushed_partial_agg_append(enable_pwa: bool, node: &PlanNode) -> Option<*const PlanNode> {
    if !enable_pwa {
        return None;
    }
    let NodeKind::Gather(g) = &node.kind else { return None };
    if g.single_copy || !g.append_aware {
        return None;
    }
    let NodeKind::Aggregate(a) = &g.input.kind else { return None };
    if a.split != AggSplit::Partial
        || a.strategy != AggStrategy::Hashed
        || a.group_keys.is_empty()
        || a.grouping_sets.is_some()
        || a.having.is_some()
    {
        return None;
    }
    let has_sub = |e: &BoundExpr| e.any(&mut |x| matches!(x.kind, ExprKind::SubPlan(_)));
    if a.aggs.iter().flat_map(|c| c.args.iter().chain(c.filter.iter())).chain(&a.group_keys).any(has_sub) {
        return None;
    }
    let input = match &a.input.kind {
        NodeKind::Project(p)
            if p.shown.is_none()
                && p.scan.is_none()
                && !p.exprs.iter().any(|e| has_sub(e) || crate::pushdown::is_volatile(e)) =>
        {
            &p.input
        }
        _ => &a.input,
    };
    match &input.kind {
        NodeKind::Append(app) if app.prune.is_none() && app.merge.is_empty() && app.children.len() >= 2 => {
            Some(std::ptr::from_ref(input))
        }
        _ => None,
    }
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

/// Give every range entry the plan shows a name of its own: the alias, or if an earlier entry has that, the alias with a
/// number. Entries are named by query level in the order the plan reaches the levels, then by their place.
pub(crate) fn name_ranges(st: &mut PlannerState<'_>, root: &mut PlanNode) {
    let enable_pwa = st.ctx.options.enable_partitionwise_aggregate;
    let append_rels = st.append_rels.clone();
    let mut skip_append_rels: HashSet<*const PlanNode> = HashSet::new();
    let mut levels: Vec<(u32, BTreeSet<u32>)> = Vec::new();
    each_node(st, root, &mut |node| {
        if let Some(app_ptr) = pushed_partial_agg_append(enable_pwa, node) {
            skip_append_rels.insert(app_ptr);
        }
        let mut level = node.level;
        let shown: Vec<u32> = match &node.kind {
            NodeKind::Append(a) => {
                if !a.rels.is_empty() {
                    if skip_append_rels.contains(&std::ptr::from_ref(node)) {
                        Vec::new()
                    } else {
                        a.rels.clone()
                    }
                } else if let Some(parent) = intermediate_append_parent(&append_rels, node) {
                    vec![parent]
                } else {
                    Vec::new()
                }
            }
            NodeKind::ModifyTable(m) => {
                // A partition left out when the plan started takes no name (PG names what the plan shows).
                let (mut scanned, mut removed) = (Vec::new(), false);
                entries_below(node, &mut scanned, &mut removed);
                let members = m.target.members.iter().map(|m| m.rt).filter(|rt| !removed || scanned.contains(rt));
                members.chain([m.target.rt]).collect()
            }
            _ => named_entry(node).map(|(of, rt)| {
                level = of;
                rt
            })
            .into_iter()
            .collect(),
        };
        if shown.is_empty() {
            return;
        }
        match levels.iter_mut().find(|(known, _)| *known == level) {
            Some((_, known)) => known.extend(shown),
            None => levels.push((level, shown.into_iter().collect())),
        }
    });
    // How often a number was put behind each name.
    let mut names: HashMap<String, u32> = HashMap::new();
    let mut given: HashMap<(u32, u32), String> = HashMap::new();
    for (level, entries) in levels {
        for rt in entries {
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
        let Some(name) = named_entry(node).and_then(|entry| given.get(&entry)) else { return };
        if let Some(alias) = scan_alias(node) {
            alias.clone_from(name);
        }
    });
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
}

/// By query level and range entry of an inheritance parent: the entry whose name stands for it in the expressions of
/// `node`. PG resolves a variable of an `Append` to the first of its inputs, and that to the parent again if the `Append`
/// has the rows of the parent.
pub(crate) fn stand_ins(st: &PlannerState<'_>, node: &PlanNode) -> HashMap<(u32, u32), u32> {
    if st.append_rels.is_empty() {
        return HashMap::new();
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
