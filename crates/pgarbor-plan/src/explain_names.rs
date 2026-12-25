//! The names EXPLAIN gives to the tables of a plan (PG `select_rtable_names_for_explain`, `ruleutils.c`
//! `set_rtable_names`), and which member of an inheritance tree stands for its parent in an expression.
use std::collections::{BTreeSet, HashMap};

use pgarbor_sql::ir::ExprKind;

use crate::context::PlannerState;
use crate::explain::each_node;
use crate::plan::{NodeKind, PlanNode, ShownProject, TableRef};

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

/// Give every range entry the plan shows a name of its own: the alias, or if an earlier entry has that, the alias with a
/// number. Entries are named by query level in the order the plan reaches the levels, then by their place.
pub(crate) fn name_ranges(st: &mut PlannerState<'_>, root: &mut PlanNode) {
    let mut levels: Vec<(u32, BTreeSet<u32>)> = Vec::new();
    each_node(st, root, &mut |node| {
        let mut level = node.level;
        let shown: Vec<u32> = match &node.kind {
            NodeKind::Append(a) => a.rels.clone(),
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
