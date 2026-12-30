//! Output ordering, hash scan target reordering, attr_needed extras, and hidden-scan term recording.

use pgarbor_common::Result;
use pgarbor_sql::ir::{BoundExpr, ExprKind};
use pgarbor_types::TypeId;

use super::dml_output::both_texts;
use super::expr::{render_one, render_with_windows, scan_term, Known, Scope, WindowText};
use super::props::{multi_relation, prop_list, HiddenScan, HASH_OUTPUT};
use crate::context::PlannerState;
use crate::explain_scan::Term;
use crate::plan::{AggStrategy, JoinType, NodeKind, PlanNode, Prop, PropValue, ShownProject};

/// When a `SeqScan` beneath a `HashJoin` exposes `tableoid` (and no row identity `ctid`), reorder its
/// `Output` list to match PostgreSQL's `build_base_rel_tlists` order: parent target list columns first,
/// then `Hash Cond` (including `SubPlan` args), then `Join Filter`, then the scan's own `Filter`.
fn hidden_seq_scan_mut(node: &mut PlanNode) -> Option<&mut PlanNode> {
    if matches!(&node.kind, NodeKind::SeqScan(_)) {
        return Some(node);
    }
    match &mut node.kind {
        NodeKind::Project(p) if p.shown.is_none() => hidden_seq_scan_mut(&mut p.input),
        _ => None,
    }
}

pub(super) fn reorder_hash_scan_output(
    child: &mut PlanNode,
    parent_vars: &[BoundExpr],
    outer_keys: &[BoundExpr],
    inner_keys: &[BoundExpr],
    join_qual: Option<&BoundExpr>,
) -> Option<Vec<String>> {
    let child_vars = child.vars.clone();
    let has_tableoid = child_vars.iter().any(|v| matches!(&v.kind, ExprKind::Column(c) if c.levels_up == 0 && c.attnum == -6));
    let has_rowid = child_vars.iter().any(|v| matches!(&v.kind, ExprKind::Column(c) if c.levels_up == 0 && (c.attnum == crate::planner::ROWID_ATTNUM || c.attnum == -1)));
    if !has_tableoid || has_rowid {
        return None;
    }
    let rt = child_vars
        .iter()
        .find_map(|v| match &v.kind {
            ExprKind::Column(c) if c.levels_up == 0 && c.attnum == -6 => Some(c.rt_index),
            _ => None,
        })?;
    let scan = hidden_seq_scan_mut(child)?;
    let NodeKind::SeqScan(seq) = &scan.kind else { return None };
    let mut order: Vec<i16> = Vec::new();
    let mut collect = |e: &BoundExpr| {
        e.walk(&mut |x: &BoundExpr| {
            if let ExprKind::Column(c) = &x.kind
                && c.levels_up == 0
                && c.rt_index == rt
                && !order.contains(&c.attnum)
            {
                order.push(c.attnum);
            }
            true
        });
    };
    for e in parent_vars {
        collect(e);
    }
    for (l, r) in outer_keys.iter().zip(inner_keys) {
        collect(l);
        collect(r);
    }
    if let Some(q) = join_qual {
        collect(q);
    }
    if let Some(f) = &seq.filter {
        collect(f);
    }
    let visible_attnums: Vec<Option<i16>> = child_vars
        .iter()
        .filter(|e| !crate::index::is_unread(e) && **e != crate::agg::grouping_mask())
        .map(|expr| match &expr.kind {
            ExprKind::Column(c) if c.levels_up == 0 && c.rt_index == rt => Some(c.attnum),
            _ => None,
        })
        .collect();
    let prop = scan.props.iter_mut().find(|p| p.key == "Output")?;
    let PropValue::List(items) = &mut prop.value else { return None };
    if visible_attnums.len() != items.len() {
        return None;
    }
    let mut ranked: Vec<(usize, String)> = visible_attnums
        .into_iter()
        .zip(items.iter().cloned())
        .enumerate()
        .map(|(orig, (attnum, text))| {
            let pos = attnum
                .and_then(|a| order.iter().position(|&x| x == a))
                .unwrap_or(order.len() + orig);
            (pos, text)
        })
        .collect();
    ranked.sort_by_key(|(pos, _)| *pos);
    let reordered: Vec<String> = ranked.into_iter().map(|(_, text)| text).collect();
    *items = reordered.clone();
    Some(reordered)
}

/// The output of the `Hash` node over `inner`: the same columns, by the names that `scope` has for what is computed there.
pub(super) fn hash_output(st: &PlannerState<'_>, inner: &PlanNode, scope: Scope<'_>, preserve_order: bool) -> Result<Option<Prop>> {
    let shown = |p: &&Prop| p.key == "Output";
    // A projection has no node of its own, the one below it shows its columns.
    let mut below = inner;
    while let (None, NodeKind::Project(p)) = (below.props.iter().find(shown), &below.kind) {
        below = &p.input;
    }
    let columns: Vec<&BoundExpr> = inner.vars.iter().filter(|e| !crate::index::is_unread(e)).collect();
    let Some(own) = below.props.iter().find(shown) else {
        if matches!(&below.kind, NodeKind::Append(_)) && !columns.is_empty() {
            let scope = Scope { qualify: multi_relation(st), ..scope };
            let items = columns.into_iter().map(|e| render_one(st, e, scope)).collect::<Result<Vec<_>>>()?;
            return Ok(Some(Prop { key: HASH_OUTPUT.into(), value: PropValue::List(items) }));
        }
        return Ok(None);
    };
    let same = !preserve_order && matches!(&own.value, PropValue::List(items) if items.len() == columns.len());
    let value = if same {
        let scope = Scope { qualify: multi_relation(st), ..scope };
        PropValue::List(columns.into_iter().map(|e| render_one(st, e, scope)).collect::<Result<_>>()?)
    } else {
        own.value.clone()
    };
    Ok(Some(Prop { key: HASH_OUTPUT.into(), value }))
}

/// Note what the columns of the sub-select read by `scan` are called, now that the node `scope` is known for that computes
/// them or passes them on.
pub(super) fn note_terms(st: &mut PlannerState<'_>, scan: &HiddenScan, scope: Scope<'_>, windows: &[(BoundExpr, WindowText)]) -> Result<()> {
    let mut terms: Vec<Option<Term>> = Vec::new();
    for (v, e) in scan.vars.iter().zip(&scan.exprs) {
        let ExprKind::Column(c) = &v.kind else { continue };
        let Some(slot) = usize::try_from(c.attnum).ok().and_then(|n| n.checked_sub(1)) else { continue };
        let known = scope.below.iter().find(|k| k.level == scope.level && k.expr == *e);
        let below = match &e.kind {
            ExprKind::Column(c) => scan_term(st, scope.level, c).cloned(),
            _ => None,
        };
        let term = match (known, below) {
            (Some(known), _) => Term { bare: known.bare.clone(), qualified: known.qualified.clone(), simple: true, merged: scan.merged },
            (None, Some(term)) => Term { merged: term.merged && scan.merged, ..term },
            (None, None) => {
                let (bare, qualified) = both_texts(st, e, scope, windows)?;
                Term { bare, qualified, simple: matches!(e.kind, ExprKind::Column(_)), merged: scan.merged }
            }
        };
        if terms.len() <= slot {
            terms.resize(slot + 1, None);
        }
        terms[slot] = Some(term);
    }
    st.scan_terms.insert((scan.level, scan.rt_index), terms);
    Ok(())
}

/// Resolve a leaf scan's `rt_index`, falling back to a unique alias match in `range_names[level]`
/// for zero-column tables (e.g. `onerow()`) whose scans have empty `vars`.
fn leaf_scan_rt(st: &PlannerState<'_>, node: &PlanNode, level: u32) -> Option<u32> {
    if let Some((_, rt)) = crate::explain_names::scanned_table(node) {
        return Some(rt);
    }
    let table = match &node.kind {
        NodeKind::SeqScan(s) => &s.table,
        NodeKind::IndexScan(s) => &s.table,
        NodeKind::BitmapHeapScan(s) => &s.table,
        NodeKind::ForeignScan(s) => &s.table,
        NodeKind::VirtualScan(s) => &s.table,
        _ => return None,
    };
    if table.alias.is_empty() {
        return None;
    }
    let names = st.range_names.get(level as usize)?;
    let mut found: Option<u32> = None;
    for (idx, (alias, _)) in names.iter().enumerate() {
        if alias == &table.alias {
            if found.is_some() {
                return None;
            }
            found = Some(idx as u32 + 1);
        }
    }
    found
}

/// Collect base `rt_index`es evaluated anywhere in `node`'s subtree (including zero-column scans
/// and dropped `Semi`/`Anti` sides) so `attr_needed_extras` treats them as covered.
fn collect_covered_rts(
    st: &PlannerState<'_>,
    node: &PlanNode,
    level: u32,
    covered: &mut crate::optimizer::relids::Relids,
) {
    match &node.kind {
        NodeKind::SeqScan(_)
        | NodeKind::IndexScan(_)
        | NodeKind::BitmapHeapScan(_)
        | NodeKind::ValuesScan(_)
        | NodeKind::FunctionScan(_)
        | NodeKind::CteScan(_)
        | NodeKind::WorkTableScan(_)
        | NodeKind::ForeignScan(_)
        | NodeKind::VirtualScan(_) => {
            if node.level == level {
                if let Some(rt) = leaf_scan_rt(st, node, level) {
                    *covered = covered.with(rt);
                }
                for v in &node.vars {
                    if let ExprKind::Column(c) = &v.kind && c.levels_up == 0 && c.attnum > 0 {
                        *covered = covered.with(c.rt_index);
                    }
                }
            }
        }
        NodeKind::Project(p) => {
            if let Some(scan) = &p.scan
                && (matches!(p.shown, Some(ShownProject::Subquery { .. })) || !scan.merged) {
                    if scan.level == level {
                        *covered = covered.with(scan.rt_index);
                    }
                    return;
                }
            collect_covered_rts(st, &p.input, level, covered);
        }
        NodeKind::NestedLoop(n) => {
            collect_covered_rts(st, &n.outer, level, covered);
            collect_covered_rts(st, &n.inner, level, covered);
        }
        NodeKind::HashJoin(h) => {
            collect_covered_rts(st, &h.outer, level, covered);
            collect_covered_rts(st, &h.inner, level, covered);
        }
        NodeKind::MergeJoin(m) => {
            collect_covered_rts(st, &m.left, level, covered);
            collect_covered_rts(st, &m.right, level, covered);
        }
        NodeKind::Append(a) => {
            for &rt in &a.rels {
                *covered = covered.with(rt);
            }
            for child in &a.children {
                collect_covered_rts(st, child, level, covered);
            }
        }
        NodeKind::Aggregate(a) => collect_covered_rts(st, &a.input, level, covered),
        NodeKind::Sort(s) => collect_covered_rts(st, &s.input, level, covered),
        NodeKind::Materialize(m) => collect_covered_rts(st, &m.input, level, covered),
        NodeKind::Memoize(m) => collect_covered_rts(st, &m.input, level, covered),
        NodeKind::Filter(f) => collect_covered_rts(st, &f.input, level, covered),
        _ => {}
    }
}

/// Collect base `rt_index`es produced by `node`'s subtree (excluding dropped `Semi`/`Anti` sides and
/// stopping at unmerged `Subquery Scan` / aggregating boundaries) plus `(rt, attnum)` columns seen in `vars`.
fn collect_output_rts(
    st: &PlannerState<'_>,
    node: &PlanNode,
    level: u32,
    rts: &mut crate::optimizer::relids::Relids,
    covered: &mut crate::optimizer::relids::Relids,
    available: &mut Vec<(u32, i16)>,
) {
    if node.level == level {
        for v in &node.vars {
            if let ExprKind::Column(c) = &v.kind && c.levels_up == 0 && c.attnum > 0 {
                let col = (c.rt_index, c.attnum);
                if !available.contains(&col) {
                    available.push(col);
                }
            }
        }
    }
    match &node.kind {
        NodeKind::SeqScan(_)
        | NodeKind::IndexScan(_)
        | NodeKind::BitmapHeapScan(_)
        | NodeKind::ValuesScan(_)
        | NodeKind::FunctionScan(_)
        | NodeKind::CteScan(_)
        | NodeKind::WorkTableScan(_)
        | NodeKind::ForeignScan(_)
        | NodeKind::VirtualScan(_) => {
            if node.level == level {
                if let Some(rt) = leaf_scan_rt(st, node, level) {
                    *covered = covered.with(rt);
                }
                for v in &node.vars {
                    if let ExprKind::Column(c) = &v.kind && c.levels_up == 0 && c.attnum > 0 {
                        *rts = rts.with(c.rt_index);
                        *covered = covered.with(c.rt_index);
                    }
                }
            }
        }
        NodeKind::Project(p) => {
            if let Some(scan) = &p.scan
                && (matches!(p.shown, Some(ShownProject::Subquery { .. })) || !scan.merged) {
                    if scan.level == level {
                        *rts = rts.with(scan.rt_index);
                        *covered = covered.with(scan.rt_index);
                    }
                    return;
                }
            collect_output_rts(st, &p.input, level, rts, covered, available);
        }
        NodeKind::NestedLoop(n) => {
            match n.join_type {
                JoinType::Semi | JoinType::Anti => {
                    collect_output_rts(st, &n.outer, level, rts, covered, available);
                    collect_covered_rts(st, &n.inner, level, covered);
                }
                JoinType::RightSemi | JoinType::RightAnti => {
                    collect_covered_rts(st, &n.outer, level, covered);
                    collect_output_rts(st, &n.inner, level, rts, covered, available);
                }
                _ => {
                    collect_output_rts(st, &n.outer, level, rts, covered, available);
                    collect_output_rts(st, &n.inner, level, rts, covered, available);
                }
            }
        }
        NodeKind::HashJoin(h) => {
            match h.join_type {
                JoinType::Semi | JoinType::Anti => {
                    collect_output_rts(st, &h.outer, level, rts, covered, available);
                    collect_covered_rts(st, &h.inner, level, covered);
                }
                JoinType::RightSemi | JoinType::RightAnti => {
                    collect_covered_rts(st, &h.outer, level, covered);
                    collect_output_rts(st, &h.inner, level, rts, covered, available);
                }
                _ => {
                    collect_output_rts(st, &h.outer, level, rts, covered, available);
                    collect_output_rts(st, &h.inner, level, rts, covered, available);
                }
            }
        }
        NodeKind::MergeJoin(m) => {
            match m.join_type {
                JoinType::Semi | JoinType::Anti => {
                    collect_output_rts(st, &m.left, level, rts, covered, available);
                    collect_covered_rts(st, &m.right, level, covered);
                }
                JoinType::RightSemi | JoinType::RightAnti => {
                    collect_covered_rts(st, &m.left, level, covered);
                    collect_output_rts(st, &m.right, level, rts, covered, available);
                }
                _ => {
                    collect_output_rts(st, &m.left, level, rts, covered, available);
                    collect_output_rts(st, &m.right, level, rts, covered, available);
                }
            }
        }
        NodeKind::Aggregate(a) if a.strategy == AggStrategy::Hashed && a.aggs.is_empty() && a.grouping_sets.is_none() => {
            collect_output_rts(st, &a.input, level, rts, covered, available);
        }
        NodeKind::Append(a) => {
            if !a.rels.is_empty() {
                for &rt in &a.rels {
                    *rts = rts.with(rt);
                    *covered = covered.with(rt);
                }
                for child in &a.children {
                    if child.level == level {
                        for v in &child.vars {
                            if let ExprKind::Column(c) = &v.kind && c.levels_up == 0 && c.attnum > 0 {
                                let col = (c.rt_index, c.attnum);
                                if !available.contains(&col) {
                                    available.push(col);
                                }
                            }
                        }
                    }
                    // Map partition-child columns onto the parent RTE via `append_rels`.
                    if let Some((_, scan_rt)) = crate::explain_names::scanned_table(child)
                        && let Some(ar) = st.append_rels.get(&(level, scan_rt))
                    {
                        for v in &child.vars {
                            if let ExprKind::Column(c) = &v.kind && c.levels_up == 0 && c.attnum > 0 && c.rt_index == scan_rt {
                                let col = (ar.parent, c.attnum);
                                if !available.contains(&col) {
                                    available.push(col);
                                }
                            }
                        }
                    }
                }
            }
        }
        NodeKind::Sort(s) => collect_output_rts(st, &s.input, level, rts, covered, available),
        NodeKind::Materialize(m) => collect_output_rts(st, &m.input, level, rts, covered, available),
        NodeKind::Memoize(m) => collect_output_rts(st, &m.input, level, rts, covered, available),
        NodeKind::Filter(f) => collect_output_rts(st, &f.input, level, rts, covered, available),
        _ => {}
    }
}

/// Return PG 18.7 `attr_needed` columns that belong to `node`'s subtree (or are projected there as
/// a PHV `PlaceHolderVar`), are still needed at a higher join (excluding final targetlist bit 0),
/// and were pruned from `node.vars` by `narrow::cut_plan`. The boolean is `true` when the column is
/// a PHV sourced from outside `node`'s own base rels (e.g. `(t1.f1)` on `Sort` in `join:10765`).
pub(super) fn render_attr_needed_output(
    st: &PlannerState<'_>,
    node: &PlanNode,
    attr_extras: &[(BoundExpr, bool)],
    join_order: &Option<Vec<(u32, i16)>>,
    scope: Scope<'_>,
    windows: &[(BoundExpr, WindowText)],
) -> Result<Option<Prop>> {
    if attr_extras.is_empty() {
        return Ok(None);
    }
    let mut extra_items = Vec::with_capacity(attr_extras.len());
    let mut extra_cols = Vec::with_capacity(attr_extras.len());
    for (col, is_phv) in attr_extras {
        let rendered = render_with_windows(st, col, scope, windows.to_vec())?;
        let text = if *is_phv && matches!(&node.kind, NodeKind::Sort(_)) {
            format!("({rendered})")
        } else {
            rendered
        };
        if !extra_items.contains(&text) {
            let col_key = match &col.kind {
                ExprKind::Column(c) if !is_phv => Some((c.rt_index, c.attnum)),
                _ => None,
            };
            extra_items.push(text);
            extra_cols.push(col_key);
        }
    }
    if let Some(order) = join_order {
        reorder_join_output_items(&mut extra_items, &extra_cols, order);
    }
    Ok((!extra_items.is_empty()).then(|| prop_list("Output", extra_items)))
}

type AttrNeededExtras = (Vec<(BoundExpr, bool)>, Option<Vec<(u32, i16)>>);

pub(super) fn attr_needed_extras(
    st: &PlannerState<'_>,
    node: &PlanNode,
    level: u32,
    existing: &[BoundExpr],
    outer_names: &[Vec<String>],
    has_parent: bool,
) -> AttrNeededExtras {
    if !has_parent {
        return (Vec::new(), None);
    }
    let eligible = matches!(
        &node.kind,
        NodeKind::SeqScan(_)
            | NodeKind::NestedLoop(_)
            | NodeKind::HashJoin(_)
            | NodeKind::MergeJoin(_)
            | NodeKind::Sort(_)
            | NodeKind::Materialize(_)
            | NodeKind::Memoize(_)
            | NodeKind::Project(_)
    ) || matches!(&node.kind, NodeKind::IndexScan(s) if s.index_only.is_none())
        || matches!(&node.kind, NodeKind::Aggregate(a) if a.strategy == AggStrategy::Hashed && a.aggs.is_empty() && a.grouping_sets.is_none());
    if !eligible {
        return (Vec::new(), None);
    }
    let mut rts = crate::optimizer::relids::Relids::EMPTY;
    let mut covered = crate::optimizer::relids::Relids::EMPTY;
    let mut available = Vec::new();
    collect_output_rts(st, node, level, &mut rts, &mut covered, &mut available);
    let base_covered = covered;
    let is_join_or_hidden_join = matches!(&node.kind, NodeKind::NestedLoop(_) | NodeKind::HashJoin(_) | NodeKind::MergeJoin(_))
        || matches!(&node.kind, NodeKind::Project(p) if p.shown.is_none() && matches!(&p.input.kind, NodeKind::NestedLoop(_) | NodeKind::HashJoin(_) | NodeKind::MergeJoin(_)));
    let join_order = if is_join_or_hidden_join && !base_covered.is_empty() {
        let key: Vec<u32> = base_covered.iter().collect();
        st.join_target_orders.get(&(level, key)).cloned()
    } else {
        None
    };
    let Some(needed) = st.attr_needed.get(&level) else { return (Vec::new(), join_order) };
    let max_rt = st.range_names.get(level as usize).map_or(0, |v| v.len() as u32);
    if max_rt == 0 || rts.is_empty() {
        return (Vec::new(), join_order);
    }
    // Include outer-join parent rels from `append_rels` so partition-child references resolve as covered.
    for (&(lvl, _child_rt), ar) in &st.append_rels {
        if lvl == level && base_covered.has(ar.parent) {
            covered = covered.with(_child_rt);
        }
    }
    let mut extras = Vec::new();
    for &((rt, attnum), at) in needed {
        if attnum <= 0 || at.is_empty() {
            continue;
        }
        let needed_at_higher_join = at.iter().any(|r| r != 0 && r <= max_rt && !covered.has(r));
        if !needed_at_higher_join {
            continue;
        }
        // PG 18.7 retains a PlaceHolderVar (`st.computed`) in `Sort` / `Nested Loop` output when
        // it is needed at a higher join and `narrow::cut_plan` kept only a compound expression
        // (such as a `MergeJoin` sort key) computed from its underlying column (`join:10765`).
        if let Some(comp) = st.computed.get(&(level, rt)) {
            if !comp.members.is_empty()
                && comp.members.iter().all(|&m| base_covered.has(m))
                && let Some((_, phv_expr)) = comp.exprs.iter().find(|(a, _)| *a == attnum)
                && let ExprKind::Column(pc) = &pgarbor_sql::predicate::strip_relabel(phv_expr).kind
                && pc.levels_up == 0
                && pc.attnum > 0
                && !base_covered.has(pc.rt_index)
            {
                let phv_col = (pc.rt_index, pc.attnum);
                let phv_bound = BoundExpr::column(0, phv_col.0, phv_col.1, TypeId::of(0));
                let phv_text = render_one(st, &phv_bound, Scope { level, qualify: multi_relation(st), outer: outer_names, below: &[], reads: false }).ok();
                let in_compound = existing.iter().any(|e| {
                    !matches!(&pgarbor_sql::predicate::strip_relabel(e).kind, ExprKind::Column(_))
                        && e.any(&mut |x| match &x.kind {
                            ExprKind::Column(c) => {
                                c.levels_up == 0 && ((c.rt_index == rt && c.attnum == attnum) || (c.rt_index == phv_col.0 && c.attnum == phv_col.1))
                            }
                            ExprKind::OuterRef(o) => {
                                phv_text.as_deref().is_some_and(|t| {
                                    outer_names.get(o.levels_up as usize).and_then(|v| v.get(o.index as usize)).map(String::as_str) == Some(t)
                                })
                            }
                            _ => false,
                        })
                });
                let already = existing.iter().any(|e| {
                    matches!(&e.kind, ExprKind::Column(c) if c.levels_up == 0 && ((c.rt_index == rt && c.attnum == attnum) || (c.rt_index == phv_col.0 && c.attnum == phv_col.1)))
                });
                if in_compound && !already {
                    extras.push((phv_bound, true));
                }
            }
            continue;
        }
        if !rts.has(rt) {
            continue;
        }
        if !available.contains(&(rt, attnum)) {
            continue;
        }
        let already = existing.iter().any(|e| matches!(&e.kind, ExprKind::Column(c) if c.levels_up == 0 && c.rt_index == rt && c.attnum == attnum));
        if already {
            continue;
        }
        extras.push((BoundExpr::column(0, rt, attnum, TypeId::of(0)), false));
    }
    (extras, join_order)
}

pub(super) fn reorder_join_output_items(
    items: &mut [String],
    item_cols: &[Option<(u32, i16)>],
    join_order: &[(u32, i16)],
) {
    if items.len() < 2 || items.len() != item_cols.len() {
        return;
    }
    // Only reorder plain-Var slots when no non-Var/PHV expression precedes a plain Var, so
    // PHVs emitted inline by `build_joinrel_tlist` keep their relative position (`subselect:2604`,
    // `join:5758, 10896`).
    if item_cols.iter().skip_while(|c| c.is_some()).any(|c| c.is_some()) {
        return;
    }
    let prefix = item_cols.iter().take_while(|c| c.is_some()).count();
    let mut paired: Vec<(usize, String)> = items[..prefix]
        .iter()
        .cloned()
        .zip(item_cols[..prefix].iter().copied())
        .enumerate()
        .map(|(orig_idx, (text, col))| {
            let pos = col
                .and_then(|c| join_order.iter().position(|o| *o == c))
                .unwrap_or(join_order.len() + orig_idx);
            (pos, text)
        })
        .collect();
    paired.sort_by_key(|(pos, _)| *pos);
    for (dst, (_, src)) in items[..prefix].iter_mut().zip(paired) {
        *dst = src;
    }
}

/// For a pushed-down `Filter:` evaluated after an outer join nulls one or both inputs, do not
/// reuse non-`Var` expressions computed below the join on the nullable side (`join:6592`:
/// `COALESCE(b.q1, '1'::bigint) > 0`), while preserving `PlaceHolderVar` `Column` entries.
pub(super) fn outer_join_filter_scope<'a>(
    join_type: JoinType,
    sc_up: Scope<'a>,
    outer_out: &[Known],
    buf: &'a mut Vec<Known>,
) -> Scope<'a> {
    if !matches!(join_type, JoinType::Left | JoinType::Right | JoinType::Full) {
        return sc_up;
    }
    *buf = sc_up
        .below
        .iter()
        .filter(|k| {
            if matches!(k.expr.kind, ExprKind::Column(_)) {
                return true;
            }
            let from_outer = outer_out.iter().any(|o| o.level == k.level && o.expr == k.expr);
            match join_type {
                JoinType::Left => from_outer,
                JoinType::Right => !from_outer,
                JoinType::Full => false,
                _ => true,
            }
        })
        .cloned()
        .collect();
    Scope { below: buf.as_slice(), ..sc_up }
}


/// The indexed expression an index condition or ordering operator compares, if it is not a plain column.
pub(super) fn indexed_expression(cond: &BoundExpr) -> Option<&BoundExpr> {
    let ExprKind::Op(op) = &cond.kind else { return None };
    op.args.first().filter(|key| matches!(key.kind, ExprKind::FuncCall(_) | ExprKind::Op(_)))
}
