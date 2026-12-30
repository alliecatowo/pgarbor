//! Shown-node annotation pass (`ann_shown`) and child `Pending` construction.

use pgarbor_common::Result;
use pgarbor_sql::ir::{BoundExpr, ExprKind};

use super::ann_shown_prep::{
    apply_hash_join_output, collect_agg_subplan_cols, collect_answered_initplans, collect_join_extra_cols,
    collect_merge_append_exprs, collect_ps_gather_order, collect_sort_append_extra, record_append_names,
    record_dummy_cte_scan_terms, render_nl_inner_params, should_push_gather_target, AppendInputScope,
};
use super::annotate::{ann, ann_owned_subplans};
use super::dml_join::{dml_child_cols, dml_join_output, DmlJoinOutput};
use super::dml_output::{
    columns_of, dml_merge_output, dml_scan_output, is_plain_scan, map_expr_to_member, member_dml_output,
    merge_child_output, outer_relabels_param, read_by, under_project_set, values_of, whole_row_scan_output,
};
use super::expr::{encloses_whole, render_one, scan_term, window_texts, Given, Known, Scope};
use super::node_props_mod::node_props;
use super::output::note_terms;
use super::props::{multi_relation, Pending};
use crate::agg::key_expr;
use crate::context::PlannerState;
use crate::explain_scan::{only_reads, over_input, terms_level};
use crate::plan::{AggSplit, InsertSpec, ModifyOp, NodeKind, PlanNode, PropValue, ShownProject};

type DmlInfo = (
    ModifyOp,
    Option<u32>,
    Vec<(i16, BoundExpr)>,
    Option<InsertSpec>,
    bool,
    Option<(Vec<BoundExpr>, Vec<BoundExpr>, bool)>,
    Option<DmlJoinOutput>,
);

struct ShownMeta {
    level: u32,
    qualify: bool,
    params: Option<Vec<BoundExpr>>,
    relabeled_params: Vec<bool>,
    nl_used: Option<Vec<BoundExpr>>,
    dml: Option<DmlInfo>,
    is_lock_rows: bool,
    push_gather_target: bool,
    gate: bool,
    computes_row: bool,
    set_exprs: Option<Vec<BoundExpr>>,
    propagates_merge: bool,
    propagates_dml: bool,
    own_grouping_sets: bool,
    gs_const_keys: Vec<BoundExpr>,
    join_extra_cols: Vec<BoundExpr>,
    is_sort: bool,
    is_gather: bool,
    is_shown_result: bool,
    is_dml_append: bool,
    ps_gather_order: Option<(Vec<BoundExpr>, Vec<BoundExpr>)>,
    sort_append_extra: Option<Vec<BoundExpr>>,
    merge_append_exprs: Vec<BoundExpr>,
    is_nl: bool,
    nl_outer_whole_rows: Vec<BoundExpr>,
    agg_subplan_cols: Vec<BoundExpr>,
}

fn gather_shown_meta(st: &PlannerState<'_>, node: &PlanNode, pend: &mut Pending) -> ShownMeta {
    let level = terms_level(node);
    let qualify = st.ctx.options.verbose || multi_relation(st);
    let (params, relabeled_params) = match &node.kind {
        NodeKind::NestedLoop(n) => {
            let relabeled: Vec<bool> = n.inner_params.iter().map(|p| outer_relabels_param(st, &n.outer, p)).collect();
            (Some(n.inner_params.clone()), relabeled)
        }
        _ => (None, Vec::new()),
    };
    let nl_used: Option<Vec<BoundExpr>> = match &node.kind {
        NodeKind::NestedLoop(n) => {
            let mut exprs: Vec<BoundExpr> = pend.output.as_ref().map(|(e, _)| e.clone()).unwrap_or_else(|| node.vars.clone());
            if let Some(q) = &n.qual {
                exprs.push(q.clone());
            }
            exprs.extend(n.inner_params.iter().cloned());
            Some(exprs)
        }
        _ => None,
    };
    let dml = match &node.kind {
        NodeKind::ModifyTable(m) => {
            let assigns = m.update.as_ref().map(|u| u.assignments.clone()).unwrap_or_default();
            let merge_out = (m.op == ModifyOp::Merge).then(|| dml_merge_output(m)).flatten();
            let has_children = !m.target.members.is_empty()
                || !st.ctx.env.snapshot().inheritance_children(m.target.table.oid).is_empty();
            let join_out = merge_out.is_none().then(|| dml_join_output(st, m, level, has_children)).flatten();
            Some((m.op, m.rowid_slot, assigns, m.insert.clone(), has_children, merge_out, join_out))
        }
        _ => None,
    };
    let is_lock_rows = matches!(&node.kind, NodeKind::LockRows(_));
    let push_gather_target = should_push_gather_target(st, node, pend);
    // PG `LockRows` carries all row-identity (`ctid`) columns in its `Output:` and passes them down.
    if is_lock_rows
        && let Some((exprs, _)) = &mut pend.output
    {
        for v in &node.vars {
            if matches!(&v.kind, ExprKind::Column(c) if c.attnum == crate::planner::ROWID_ATTNUM) && !exprs.contains(v) {
                exprs.push(v.clone());
            }
        }
    }
    let gate = matches!(&node.kind, NodeKind::Filter(f) if f.gate);
    let computes_row = matches!(&node.kind, NodeKind::Project(p) if matches!(p.shown, Some(ShownProject::Result)));
    let set_exprs: Option<Vec<BoundExpr>> = match &node.kind {
        NodeKind::ProjectSet(p) => Some(p.exprs.iter().map(|e| over_input(e, &p.input)).collect()),
        _ => None,
    };
    let is_join = matches!(&node.kind, NodeKind::NestedLoop(_) | NodeKind::HashJoin(_) | NodeKind::MergeJoin(_));
    let propagates_merge = is_join || matches!(&node.kind, NodeKind::Sort(_));
    let propagates_dml = propagates_merge || matches!(&node.kind, NodeKind::Materialize(_) | NodeKind::Memoize(_) | NodeKind::Append(_));
    let own_grouping_sets = matches!(&node.kind, NodeKind::Aggregate(a) if a.grouping_sets.is_some());
    // Under a grouping-sets `GroupAggregate`, PG includes constant grouping sort keys in the
    // `Sort` node's `Output:` (parenthesized) and its scan child's `Output:` (bare).
    let mut gs_const_keys: Vec<BoundExpr> = Vec::new();
    if pend.wrap_const_sort
        && let NodeKind::Sort(s) = &node.kind
    {
        let existing = pend.output.as_ref().map(|(e, _)| e.as_slice()).unwrap_or(&node.vars);
        for k in &s.keys {
            if matches!(pgarbor_sql::predicate::strip_relabel(key_expr(st, &k.expr)).kind, ExprKind::Const(_))
                && !existing.contains(&k.expr)
                && !gs_const_keys.contains(&k.expr)
            {
                gs_const_keys.push(k.expr.clone());
            }
        }
        if !gs_const_keys.is_empty() {
            let mut extended = gs_const_keys.clone();
            extended.extend(existing.iter().cloned());
            pend.output = Some((extended, level));
        }
    }
    let join_extra_cols = collect_join_extra_cols(node);
    let is_sort = matches!(&node.kind, NodeKind::Sort(_));
    let is_gather = matches!(&node.kind, NodeKind::Gather(_));
    let is_shown_result = matches!(&node.kind, NodeKind::Project(p) if p.shown == Some(ShownProject::Result));
    let is_dml_append = matches!(&node.kind, NodeKind::Append(_)) && pend.row_change;
    let ps_gather_order = collect_ps_gather_order(st, node);
    let sort_append_extra = collect_sort_append_extra(st, node);
    let merge_append_exprs = collect_merge_append_exprs(st, node);
    let is_nl = matches!(&node.kind, NodeKind::NestedLoop(_));
    let nl_outer_whole_rows: Vec<BoundExpr> = match &node.kind {
        NodeKind::NestedLoop(n) => n
            .inner_params
            .iter()
            .filter(|p| matches!(&p.kind, ExprKind::Column(c) if c.levels_up == 0 && c.attnum == 0))
            .cloned()
            .collect(),
        _ => Vec::new(),
    };
    let agg_subplan_cols = collect_agg_subplan_cols(node, pend);
    ShownMeta {
        level,
        qualify,
        params,
        relabeled_params,
        nl_used,
        dml,
        is_lock_rows,
        push_gather_target,
        gate,
        computes_row,
        set_exprs,
        propagates_merge,
        propagates_dml,
        own_grouping_sets,
        gs_const_keys,
        join_extra_cols,
        is_sort,
        is_gather,
        is_shown_result,
        is_dml_append,
        ps_gather_order,
        sort_append_extra,
        merge_append_exprs,
        is_nl,
        nl_outer_whole_rows,
        agg_subplan_cols,
    }
}

fn build_child_pending(
    st: &PlannerState<'_>,
    meta: &ShownMeta,
    pend: &Pending,
    i: usize,
    child: &PlanNode,
) -> Pending {
    let mut child_pend = Pending {
        is_nl_outer: i == 0 && meta.is_nl,
        ancestor_subplan_cols: meta.agg_subplan_cols.clone(),
        in_nestloop_inner: (meta.is_nl && i == 1) || pend.in_nestloop_inner,
        has_parent: terms_level(child) == meta.level,
        ..Pending::default()
    };
    if i == 0 && meta.is_nl {
        child_pend.nl_outer_whole_rows = meta.nl_outer_whole_rows.clone();
    }
    if i == 0 {
        if let Some((_, _, _, _, _, Some((merge_out, join_cols, partitioned)), _)) = &meta.dml {
            child_pend.output = Some((merge_out.clone(), terms_level(child)));
            child_pend.merge_cols = Some((merge_out.clone(), join_cols.clone(), *partitioned));
        } else if let Some((_, _, _, _, _, None, Some((join_out, needed, target_rt, join_level)))) = &meta.dml {
            child_pend.output = Some((join_out.clone(), *join_level));
            child_pend.dml_cols = Some((needed.clone(), *target_rt));
        } else {
            child_pend.output = meta.dml.as_ref().and_then(|(op, slot, assigns, insert, inherited, _, _)| {
                dml_scan_output(*op, *slot, assigns, insert.as_ref(), child, *inherited)
            });
            child_pend.row_change = matches!(meta.dml, Some((ModifyOp::Update | ModifyOp::Delete, ..))) && child_pend.output.is_some();
        }
        if meta.is_lock_rows || meta.push_gather_target {
            child_pend.output = pend.output.clone();
        }
        if let Some(exprs) = &meta.set_exprs {
            if let Some((ref query_order, ref sort_order)) = meta.ps_gather_order {
                child_pend.output = Some((query_order.clone(), terms_level(child)));
                child_pend.gather_sort_order = sort_order.clone();
            } else {
                child_pend.output = under_project_set(exprs, child);
            }
        }
        if !pend.gather_sort_order.is_empty() {
            if meta.is_gather {
                child_pend.output = pend.output.clone();
                child_pend.gather_sort_order = pend.gather_sort_order.clone();
            } else if meta.is_shown_result || meta.is_sort {
                child_pend.output = Some((pend.gather_sort_order.clone(), terms_level(child)));
                child_pend.gather_sort_order = pend.gather_sort_order.clone();
            }
        }
        if child_pend.output.is_none()
            && let Some(used) = &meta.nl_used
        {
            let refs: Vec<&BoundExpr> = used.iter().collect();
            child_pend.output = whole_row_scan_output(child, &refs);
        }
        // PG's gating `Result` computes that target list, and the scan (or `Append`) below it returns the columns it reads.
        if (meta.gate || meta.computes_row) && pend.row_change && (is_plain_scan(child) || matches!(&child.kind, NodeKind::Append(_))) {
            child_pend.output = pend.output.as_ref().map(|(exprs, _)| {
                let read = if meta.gate { read_by(exprs, child) } else { columns_of(exprs) };
                (read, terms_level(child))
            });
            if matches!(&child.kind, NodeKind::Append(_)) {
                child_pend.row_change = true;
            }
        }
        if meta.own_grouping_sets {
            child_pend.wrap_const_sort = true;
        }
        if !meta.gs_const_keys.is_empty() && is_plain_scan(child) {
            let mut child_out = meta.gs_const_keys.clone();
            child_out.extend(child.vars.iter().cloned());
            child_pend.output = Some((child_out, terms_level(child)));
        }
        if let Some(ref extra) = meta.sort_append_extra
            && matches!(&child.kind, NodeKind::Project(p) if p.shown == Some(ShownProject::Result))
        {
            let mut child_out = child.vars.clone();
            for e in extra {
                if !child_out.contains(e) {
                    child_out.push(e.clone());
                }
            }
            child_pend.output = Some((child_out, terms_level(child)));
            child_pend.sort_result_exprs = extra.clone();
        }
    }
    apply_child_propagation(st, meta, pend, child, &mut child_pend);
    child_pend
}

fn apply_child_propagation(
    st: &PlannerState<'_>,
    meta: &ShownMeta,
    pend: &Pending,
    child: &PlanNode,
    child_pend: &mut Pending,
) {
    if meta.is_dml_append
        && let Some((wanted, _)) = &pend.output
        && let Some(mapped) = member_dml_output(child, wanted)
    {
        child_pend.output = Some(mapped);
        child_pend.row_change = true;
    }
    if !meta.merge_append_exprs.is_empty() {
        let mut extra = Vec::new();
        for expr in &meta.merge_append_exprs {
            if let Some(mapped) = map_expr_to_member(child, expr)
                && !child.vars.contains(&mapped)
            {
                extra.push(mapped);
            }
        }
        if !extra.is_empty() {
            let mut child_out: Vec<BoundExpr> = child
                .vars
                .iter()
                .map(|v| map_expr_to_member(child, v).unwrap_or_else(|| v.clone()))
                .collect();
            for e in &extra {
                if !child_out.contains(e) {
                    child_out.push(e.clone());
                }
            }
            child_pend.output = Some((child_out, terms_level(child)));
            child_pend.merge_sort_exprs = extra;
        }
    }
    if !pend.merge_sort_exprs.is_empty() && meta.is_sort {
        let mut child_out: Vec<BoundExpr> = child
            .vars
            .iter()
            .map(|v| map_expr_to_member(child, v).unwrap_or_else(|| v.clone()))
            .collect();
        for e in &pend.merge_sort_exprs {
            if !child_out.contains(e) {
                child_out.push(e.clone());
            }
        }
        child_pend.output = Some((child_out, terms_level(child)));
        child_pend.merge_sort_exprs = pend.merge_sort_exprs.clone();
    }
    if meta.propagates_merge
        && let Some((merge_out, join_cols, partitioned)) = &pend.merge_cols
    {
        let cols = merge_child_output(child, merge_out, join_cols, *partitioned);
        if !cols.is_empty() {
            child_pend.output = Some((cols, terms_level(child)));
        }
        child_pend.merge_cols = Some((merge_out.clone(), join_cols.clone(), *partitioned));
    }
    if meta.propagates_dml
        && let Some((dml_needed, target_rt)) = &pend.dml_cols
    {
        // Insert join key columns before trailing non-target `tableoid` columns so child
        // scans match PG 18.7 (`returning:710,722`: `foo_2.f1, foo_2.f3, foo_2.ctid, foo_2.f2, foo_2.tableoid`).
        let insert_at = dml_needed
            .iter()
            .position(|c| {
                matches!(&c.kind, ExprKind::Column(ec)
                    if ec.levels_up == 0
                        && ec.attnum == crate::build_dml::TABLEOID_ATTNUM
                        && Some(ec.rt_index) != *target_rt)
            })
            .unwrap_or(dml_needed.len());
        let mut merged_needed = dml_needed[..insert_at].to_vec();
        for c in &meta.join_extra_cols {
            if !dml_needed.contains(c) && !merged_needed.contains(c) {
                merged_needed.push(c.clone());
            }
        }
        for c in &dml_needed[insert_at..] {
            if !merged_needed.contains(c) {
                merged_needed.push(c.clone());
            }
        }
        let mut cols = dml_child_cols(st, child, &merged_needed, *target_rt);
        // For non-top DML HashJoin children, group outputs by `rt_index` in ascending order
        // (`returning:710,722`: `foo_1` before `joinme_1`; `joinme` before `foo_2`).
        let mut cur = child;
        while let NodeKind::Project(p) = &cur.kind && p.shown.is_none() {
            cur = &p.input;
        }
        if matches!(&cur.kind, NodeKind::HashJoin(_)) {
            cols.sort_by_key(|e| match &e.kind {
                ExprKind::Column(c) => c.rt_index,
                _ => u32::MAX,
            });
        }
        if !cols.is_empty() {
            child_pend.output = Some((cols, terms_level(child)));
        }
        child_pend.dml_cols = Some((merged_needed, *target_rt));
    }
}

/// Annotate a shown node: its children (the inner side of a nested loop runs with the rendered `inner_params` pushed),
/// then the names of the sub-selects folded into it, then its properties.
pub(super) fn ann_shown(
    st: &mut PlannerState<'_>,
    node: &mut PlanNode,
    mut pend: Pending,
    outer: &mut Vec<Vec<String>>,
    visited: &mut [bool],
) -> Result<Given> {
    let meta = gather_shown_meta(st, node, &mut pend);
    let mut under: Vec<Known> = Vec::new();
    let mut input = Given::default();
    for (i, child) in node.children_mut().into_iter().enumerate() {
        let params = meta.params.as_deref().filter(|_| i == 1);
        if let Some(params) = params {
            let texts = render_nl_inner_params(st, params, &meta.relabeled_params, meta.level, outer.as_slice(), &under)?;
            outer.push(texts);
        }
        let child_pend = build_child_pending(st, &meta, &pend, i, child);
        let given = ann(st, child, child_pend, outer, visited);
        if params.is_some() {
            outer.pop();
        }
        let mut given = given?;
        under.append(&mut given.out);
        if i == 0 {
            input = given;
        }
    }
    st.stand_ins = crate::explain_names::stand_ins(st, node);
    if let NodeKind::Aggregate(a) = &node.kind {
        // PG has the input compute the keys.
        let scope = Scope { level: meta.level, qualify: meta.qualify, outer: outer.as_slice(), below: &input.under, reads: input.reads };
        let keys = values_of(st, &a.group_keys, &under, scope, &input.windows, &|_| true)?;
        under.extend(keys);
    }
    record_append_names(
        st,
        node,
        AppendInputScope {
            level: meta.level,
            qualify: meta.qualify,
            outer: outer.as_slice(),
            under: &input.under,
            reads: input.reads,
            windows: &input.windows,
        },
        &mut under,
    )?;
    if matches!(&node.kind, NodeKind::Aggregate(a) if a.split == AggSplit::Final) {
        under.retain(|k| !matches!(k.expr.kind, ExprKind::Aggref(_)) && !k.bare.starts_with("(PARTIAL "));
    }
    let reads = only_reads(node);
    record_dummy_cte_scan_terms(st, node, &pend, meta.level);
    let windows = window_texts(st, node, Scope { level: meta.level, qualify: meta.qualify, outer: outer.as_slice(), below: &under, reads })?;
    for scan in std::mem::take(&mut pend.scans).iter().rev() {
        note_terms(st, scan, Scope { level: scan.within, qualify: meta.qualify, outer: outer.as_slice(), below: &under, reads }, &windows)?;
    }
    if pend.merge_cols.is_some()
        && let NodeKind::Project(p) = &node.kind
        && matches!(p.shown, Some(ShownProject::Subquery { .. }))
    {
        for v in &node.vars {
            if let ExprKind::Column(c) = &v.kind && c.levels_up == 0 {
                st.result_outputs.remove(&(meta.level, c.rt_index));
            }
        }
    }
    let scope_pre = Scope { level: meta.level, qualify: meta.qualify, outer: outer.as_slice(), below: &under, reads: false };
    let (answered, answered_out) = collect_answered_initplans(st, node, meta.level, scope_pre, &windows)?;
    let props_under: Vec<Known>;
    let props_below = if answered.is_empty() {
        under.as_slice()
    } else {
        let mut combined = under.clone();
        for known in &answered {
            combined.retain(|k| k.expr != known.expr);
            combined.push(known.clone());
        }
        props_under = combined;
        props_under.as_slice()
    };
    let mut props = node_props(st, node, &pend, outer.as_slice(), props_below, &input, &windows)?;
    if meta.push_gather_target
        && let Some((exprs, _)) = &pend.output
    {
        for prop in &mut props {
            if prop.key == "Output"
                && let PropValue::List(items) = &mut prop.value
                && items.len() == exprs.len()
            {
                for (item, expr) in items.iter_mut().zip(exprs) {
                    if !matches!(expr.kind, ExprKind::Column(_) | ExprKind::InputRef(_) | ExprKind::Const(_))
                        && !(item.starts_with('(') && item.ends_with(')'))
                    {
                        *item = format!("({item})");
                    }
                }
            }
        }
    }
    let hash_scope = Scope { level: meta.level, qualify: meta.qualify, outer: outer.as_slice(), below: &under, reads: false };
    apply_hash_join_output(st, node, &pend, hash_scope, &mut props)?;
    node.props = props;
    ann_owned_subplans(st, node, &under, outer, visited)?;
    let computed = |v: &BoundExpr| match &node.kind {
        NodeKind::Sort(s) => s.keys.iter().any(|k| k.expr == *v),
        NodeKind::WindowAgg(w) => w.partition_by.iter().chain(w.order_by.iter().map(|k| &k.expr)).any(|e| e == v),
        NodeKind::NestedLoop(_) | NodeKind::HashJoin(_) | NodeKind::MergeJoin(_) => {
            matches!(&v.kind, ExprKind::Column(c) if scan_term(st, meta.level, c).is_some_and(|t| !t.simple) && !under.iter().any(|k| k.level == meta.level && k.expr == *v))
        }
        NodeKind::Materialize(_) | NodeKind::Memoize(_) => false,
        _ => true,
    };
    let scope = Scope { level: meta.level, qualify: meta.qualify, outer: outer.as_slice(), below: &under, reads: false };
    let mut out = if pend.merge_cols.is_some()
        && matches!(&node.kind, NodeKind::Project(p) if matches!(p.shown, Some(ShownProject::Subquery { .. })))
    {
        Vec::new()
    } else {
        values_of(st, &node.vars, &under, scope, &windows, &computed)?
    };
    if matches!(&node.kind, NodeKind::Aggregate(a) if a.split == AggSplit::Partial) {
        for known in &mut out {
            if matches!(known.expr.kind, ExprKind::Aggref(_)) {
                let inner_b = known.bare.strip_prefix('(').and_then(|s| s.strip_suffix(')')).unwrap_or(&known.bare);
                let inner_q = known.qualified.strip_prefix('(').and_then(|s| s.strip_suffix(')')).unwrap_or(&known.qualified);
                known.bare = format!("(PARTIAL {inner_b})");
                known.qualified = format!("(PARTIAL {inner_q})");
            }
        }
    }
    for known in answered_out {
        out.retain(|k| k.expr != known.expr);
        out.push(known);
    }
    let mut gs_known = Vec::with_capacity(meta.gs_const_keys.len());
    for k in meta.gs_const_keys {
        let text = render_one(st, &k, scope)?;
        let wrapped = if encloses_whole(&text) { text } else { format!("({text})") };
        gs_known.push(Known { level: meta.level, expr: k, bare: wrapped.clone(), qualified: wrapped });
    }
    for known in answered {
        under.retain(|k| k.expr != known.expr);
        under.push(known);
    }
    under.extend(gs_known);
    Ok(Given { under, out, windows, reads })
}
