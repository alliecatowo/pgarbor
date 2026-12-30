//! VERBOSE `Output:` property builders extracted from `node_props`.

use pgarbor_common::Result;
use pgarbor_sql::ir::{BoundExpr, ExprKind, SubLinkKind};

use super::expr::{encloses_whole, render_with_windows, scan_term, under_setop_append, Known, Scope, WindowText};
use super::labels::entry_columns;
use super::output::{attr_needed_extras, render_attr_needed_output, reorder_join_output_items};
use super::props::{multi_relation, prop_list, Pending, DUMMY_SINGLE_REL};
use crate::agg::key_expr;
use crate::context::PlannerState;
use crate::explain_scan::{over_input, over_row};
use crate::plan::{AggSplit, AggStrategy, IndexScan, NodeKind, PlanNode, Prop, ShownProject};

enum OutputSrc<'a> {
    Borrowed(&'a [BoundExpr], u32),
    Owned(Vec<BoundExpr>, u32),
}

impl OutputSrc<'_> {
    fn as_parts(&self) -> (&[BoundExpr], u32) {
        match self {
            OutputSrc::Borrowed(s, l) => (s, *l),
            OutputSrc::Owned(v, l) => (v.as_slice(), *l),
        }
    }
}

fn select_output_src<'a>(
    st: &PlannerState<'_>,
    node: &'a PlanNode,
    pend: &'a Pending,
    level: u32,
) -> Option<OutputSrc<'a>> {
    match &pend.output {
        // PG `show_plan_tlist`: "not real helpful".
        _ if matches!(node.kind, NodeKind::Append(_)) => None,
        Some((exprs, lvl)) => {
            // PG `create_scan_plan`: an unfiltered `SeqScan` on the outer side of a `NestedLoop`
            // uses its physical targetlist (`use_physical_tlist`, `subselect:2833`).
            if pend.is_nl_outer
                && pend.filters.is_empty()
                && let NodeKind::SeqScan(s) = &node.kind
                && s.filter.is_none()
                && exprs.len() < node.vars.len()
                && let Some((_, scan_rt)) = crate::explain_names::scanned_table(node)
                && exprs.iter().all(|e| matches!(&e.kind, ExprKind::Column(c) if c.levels_up == 0 && c.attnum > 0 && c.rt_index == scan_rt))
            {
                Some(OutputSrc::Borrowed(node.vars.as_slice(), level))
            } else {
                Some(OutputSrc::Borrowed(exprs.as_slice(), *lvl))
            }
        }
        None => match &node.kind {
            NodeKind::Result(r) => {
                if r.one_time_filter.as_ref().is_some_and(BoundExpr::is_false_const)
                    && !node.vars.is_empty()
                    && r.exprs.iter().all(BoundExpr::is_null_const)
                {
                    Some(OutputSrc::Borrowed(node.vars.as_slice(), level))
                } else {
                    Some(OutputSrc::Borrowed(r.exprs.as_slice(), level))
                }
            }
            NodeKind::ProjectSet(p) => {
                let projected = p.exprs.iter().map(|e| over_input(e, &p.input)).collect();
                Some(OutputSrc::Owned(projected, level))
            }
            NodeKind::Project(p) if p.scan.is_none() => {
                let projected = p.exprs.iter().map(|e| over_input(e, &p.input)).collect();
                Some(OutputSrc::Owned(projected, level))
            }
            // A bitmap has no target list; its `vars` only name the columns of `Index Cond`.
            NodeKind::BitmapIndexScan(_) => None,
            // PG's target list of ModifyTable is its RETURNING list, read from the statement's rows.
            NodeKind::ModifyTable(m) if !m.returning.is_empty() => {
                let row = st.dml_rows.get(&level).map(|r| r.returning_row(&m.target)).unwrap_or_default();
                let columns = m.target.meta.columns.len();
                let projected = m.returning.iter().map(|e| crate::explain_rows::name_whole_rows(over_row(e, &row), columns)).collect();
                Some(OutputSrc::Owned(projected, level))
            }
            NodeKind::IndexScan(IndexScan { index_only: Some(only), .. }) => {
                let read = |a: &i16| {
                    let listed = |l: &Vec<bool>| usize::try_from(a - 1).ok().is_some_and(|i| l.get(i) == Some(&true));
                    only.listed.as_ref().is_none_or(listed)
                };
                let columns: Vec<i16> = only.columns.iter().copied().filter(read).collect();
                let in_index = entry_columns(&node.vars, &columns);
                Some(OutputSrc::Owned(in_index, level))
            }
            _ if node.vars.is_empty() => None,
            _ => Some(OutputSrc::Borrowed(node.vars.as_slice(), level)),
        },
    }
}

fn append_seq_scan_extras(
    st: &PlannerState<'_>,
    node: &PlanNode,
    pend: &Pending,
    exprs: &[BoundExpr],
    scope: Scope<'_>,
    windows: &[(BoundExpr, WindowText)],
    items: &mut Vec<String>,
) -> Result<()> {
    let NodeKind::SeqScan(s) = &node.kind else {
        return Ok(());
    };
    if pend.row_change {
        return Ok(());
    }
    let mut extra_cols: Vec<BoundExpr> = Vec::new();
    for col in &pend.ancestor_subplan_cols {
        if !extra_cols.contains(col) && !exprs.contains(col) && node.vars.contains(col) {
            extra_cols.push(col.clone());
        }
    }
    if let Some((_, scan_rt)) = crate::explain_names::scanned_table(node) {
        for col in &pend.nl_outer_whole_rows {
            if matches!(&col.kind, ExprKind::Column(c) if c.levels_up == 0 && c.attnum == 0 && c.rt_index == scan_rt)
                && !extra_cols.contains(col)
                && !exprs.contains(col)
            {
                extra_cols.push(col.clone());
            }
        }
    }
    for col in extra_cols {
        let text = render_with_windows(st, &col, scope, windows.to_vec())?;
        if !items.contains(&text) {
            items.push(text);
        }
    }
    // PG `create_scan_plan`: a parameterized SeqScan emitting a lateral/PHV
    // expression referencing another relation disables `use_physical_tlist` and
    // keeps its own Vars referenced by its pushed-down join filter first
    // (`subselect:2431, 2544`: `t3.q2, (t2.q1 + 1)` and `t3.q1, t2.q2`).
    if let Some((_, scan_rt)) = crate::explain_names::scanned_table(node) {
        let has_outer_output = exprs.iter().any(|e| {
            e.any(&mut |x| matches!(&x.kind, ExprKind::OuterRef(_)))
        });
        if has_outer_output {
            let mut filter_own: Vec<BoundExpr> = Vec::new();
            for f in s.filter.iter().chain(pend.filters.iter().map(|(e, _)| e)) {
                if !f.any(&mut |x| matches!(&x.kind, ExprKind::OuterRef(_))) {
                    continue;
                }
                f.walk(&mut |x: &BoundExpr| {
                    if matches!(&x.kind, ExprKind::Column(c) if c.levels_up == 0 && c.attnum > 0 && c.rt_index == scan_rt)
                        && !filter_own.contains(x)
                        && !exprs.contains(x)
                    {
                        filter_own.push(x.clone());
                    }
                    true
                });
            }
            let mut prepend: Vec<String> = Vec::new();
            for col in filter_own {
                let text = render_with_windows(st, &col, scope, windows.to_vec())?;
                if !items.contains(&text) && !prepend.contains(&text) {
                    prepend.push(text);
                }
            }
            if !prepend.is_empty() {
                prepend.append(items);
                *items = prepend;
            }
        }
    }
    Ok(())
}

fn append_sort_subplan_args(
    st: &PlannerState<'_>,
    node: &PlanNode,
    exprs: &[BoundExpr],
    mask: &BoundExpr,
    scope: Scope<'_>,
    windows: &[(BoundExpr, WindowText)],
    items: &mut Vec<String>,
) -> Result<()> {
    let NodeKind::Sort(s) = &node.kind else {
        return Ok(());
    };
    let mut cur = &s.input;
    while let NodeKind::Project(p) = &cur.kind && p.shown.is_none() {
        cur = &p.input;
    }
    if !matches!(&cur.kind, NodeKind::SeqScan(_)) {
        return Ok(());
    }
    let mut extra_cols: Vec<BoundExpr> = Vec::new();
    for e in exprs.iter().filter(|e| !crate::index::is_unread(e) && *e != mask) {
        e.walk(&mut |x: &BoundExpr| {
            if let ExprKind::SubPlan(sp) = &x.kind && sp.kind != SubLinkKind::Row {
                for arg in &sp.args {
                    if matches!(&arg.kind, ExprKind::Column(c) if c.levels_up == 0 && c.attnum > 0)
                        && !extra_cols.contains(arg)
                        && !exprs.contains(arg)
                    {
                        extra_cols.push(arg.clone());
                    }
                }
            }
            true
        });
    }
    for col in extra_cols {
        let text = render_with_windows(st, &col, scope, windows.to_vec())?;
        if !items.contains(&text) {
            items.push(text);
        }
    }
    Ok(())
}

struct WrapOutputCtx<'a> {
    exprs: &'a [BoundExpr],
    mask: &'a BoundExpr,
    scope: Scope<'a>,
    sc_up: Scope<'a>,
    sc_keys: Scope<'a>,
}

fn wrap_output_items(
    st: &PlannerState<'_>,
    node: &PlanNode,
    pend: &Pending,
    ctx: &WrapOutputCtx<'_>,
    items: &mut [String],
) {
    let WrapOutputCtx { exprs, mask, scope, sc_up, sc_keys } = *ctx;
    let wrap_merge_on_self = matches!(&node.kind, NodeKind::Sort(_)) && !pend.merge_sort_exprs.is_empty();
    let from_setop_result = matches!(&node.kind, NodeKind::Project(p) if p.shown == Some(ShownProject::Result) && under_setop_append(&p.input));
    let merge_append_result_keys: Vec<BoundExpr> = match &node.kind {
        NodeKind::Project(p) if p.shown == Some(ShownProject::Result) => {
            let mut cur = &p.input;
            while let NodeKind::Project(hp) = &cur.kind && hp.shown.is_none() {
                cur = &hp.input;
            }
            match &cur.kind {
                NodeKind::Append(a) if !a.merge.is_empty() => a
                    .merge
                    .iter()
                    .filter(|k| !matches!(pgarbor_sql::predicate::strip_relabel(&k.expr).kind, ExprKind::Column(_) | ExprKind::Const(_)))
                    .map(|k| k.expr.clone())
                    .collect(),
                _ => Vec::new(),
            }
        }
        _ => Vec::new(),
    };
    let gs_sort_consts: Vec<BoundExpr> = if pend.wrap_const_sort {
        if let NodeKind::Sort(s) = &node.kind {
            s.keys
                .iter()
                .filter(|k| matches!(pgarbor_sql::predicate::strip_relabel(key_expr(st, &k.expr)).kind, ExprKind::Const(_)))
                .map(|k| k.expr.clone())
                .collect()
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };
    for (item, expr) in items.iter_mut().zip(exprs.iter().filter(|e| !crate::index::is_unread(e) && *e != mask)) {
        let target = pgarbor_sql::predicate::strip_relabel(key_expr(st, expr));
        let inner = match &target.kind {
            ExprKind::Cast(c) => pgarbor_sql::predicate::strip_relabel(&c.arg),
            _ => target,
        };
        let from_term = matches!(&inner.kind, ExprKind::Column(c) if scan_term(st, scope.level, c).is_some_and(|t| !t.simple));
        let from_const_or_cast = matches!(target.kind, ExprKind::Const(_) | ExprKind::Cast(_));
        let from_gs_sort_const = matches!(target.kind, ExprKind::Const(_))
            && gs_sort_consts.iter().any(|k| pgarbor_sql::predicate::strip_relabel(key_expr(st, k)) == target);
        let from_merge_sort = wrap_merge_on_self && pend.merge_sort_exprs.contains(expr);
        let from_merge_append_result = !item.starts_with("((") && merge_append_result_keys.iter().any(|k| k == expr);
        let should_wrap = from_merge_sort
            || from_merge_append_result
            || (!encloses_whole(item)
                && ((from_setop_result && (from_const_or_cast || from_term))
                    || from_gs_sort_const
                    || (from_term && matches!(&node.kind, NodeKind::Project(p) if p.shown == Some(ShownProject::Result)))
                    || (matches!(target.kind, ExprKind::Const(_))
                        && sc_keys.below.iter().chain(sc_up.below.iter()).any(|k| {
                            k.level == sc_up.level
                                && pgarbor_sql::predicate::strip_relabel(key_expr(st, &k.expr)) == target
                        }))));
        if should_wrap {
            *item = format!("({item})");
        }
    }
}

fn insert_attr_extras(
    st: &PlannerState<'_>,
    node: &PlanNode,
    attr_extras: &[(BoundExpr, bool)],
    scope: Scope<'_>,
    windows: &[(BoundExpr, WindowText)],
    items: &mut Vec<String>,
    item_cols: &mut Vec<Option<(u32, i16)>>,
) -> Result<()> {
    for (col, is_phv) in attr_extras {
        let rendered = render_with_windows(st, col, scope, windows.to_vec())?;
        let text = if *is_phv && matches!(&node.kind, NodeKind::Sort(_)) {
            format!("({rendered})")
        } else {
            rendered.clone()
        };
        if items.iter().any(|it| *it == text || *it == rendered) {
            continue;
        }
        let col_key = if *is_phv {
            None
        } else {
            match &col.kind {
                ExprKind::Column(c) => Some((c.rt_index, c.attnum)),
                _ => None,
            }
        };
        let insert_at = if let Some((rt, _)) = col_key {
            item_cols
                .iter()
                .position(|r| match r {
                    Some((existing_rt, _)) => *existing_rt > rt,
                    None => true,
                })
                .unwrap_or(items.len())
        } else {
            item_cols.iter().position(Option::is_none).unwrap_or(items.len())
        };
        items.insert(insert_at, text);
        item_cols.insert(insert_at, col_key);
    }
    Ok(())
}

pub(super) struct VerboseOutputCtx<'a> {
    pub level: u32,
    pub sc_up: Scope<'a>,
    pub sc_keys: Scope<'a>,
    pub windows: &'a [(BoundExpr, WindowText)],
}

pub(super) fn push_verbose_output_prop(
    st: &PlannerState<'_>,
    node: &PlanNode,
    pend: &Pending,
    ctx: &VerboseOutputCtx<'_>,
    props: &mut Vec<Prop>,
) -> Result<()> {
    let VerboseOutputCtx { level, sc_up, sc_keys, windows } = *ctx;
    let Some(src) = select_output_src(st, node, pend, level) else {
        if pend.dml_cols.is_none() && pend.merge_cols.is_none() && !pend.row_change {
            let (attr_extras, join_order) = attr_needed_extras(st, node, level, &[], sc_up.outer, pend.has_parent);
            if !attr_extras.is_empty() {
                let scope = Scope {
                    level,
                    qualify: multi_relation(st) && !st.scratch.contains_key(DUMMY_SINGLE_REL),
                    ..sc_up
                };
                if let Some(prop) = render_attr_needed_output(st, node, &attr_extras, &join_order, scope, windows)? {
                    props.push(prop);
                }
            }
        }
        return Ok(());
    };
    let (exprs, lvl) = src.as_parts();
    let is_partial_agg = matches!(&node.kind, NodeKind::Aggregate(a) if a.split == AggSplit::Partial);
    let is_final_agg = matches!(&node.kind, NodeKind::Aggregate(a) if a.split == AggSplit::Final);
    let final_below: Vec<Known>;
    let scope_below = if is_final_agg {
        final_below = sc_up.below.iter().filter(|k| !matches!(k.expr.kind, ExprKind::Aggref(_))).cloned().collect();
        final_below.as_slice()
    } else if pend.merge_cols.is_some()
        && matches!(&node.kind, NodeKind::Project(p) if matches!(p.shown, Some(ShownProject::Subquery { .. })))
    {
        &[]
    } else {
        sc_up.below
    };
    // PG `show_plan_tlist`: Vars are prefixed only when the range table has several entries.
    let scope = Scope {
        level: lvl,
        qualify: multi_relation(st) && !st.scratch.contains_key(DUMMY_SINGLE_REL),
        below: scope_below,
        ..sc_up
    };
    let mut items = Vec::with_capacity(exprs.len());
    // The mask column of grouping sets is no expression of the query.
    let mask = crate::agg::grouping_mask();
    let view_target = match &node.kind {
        NodeKind::ModifyTable(m) if !m.returning.is_empty() && m.target.meta.kind == pgarbor_catalog::model::RelKind::View => {
            Some((m.target.rt, m.target.table.alias.as_str(), &m.target.meta.columns))
        }
        _ => None,
    };
    for e in exprs.iter().filter(|e| !crate::index::is_unread(e) && **e != mask) {
        let mut text = if let (Some((rt, alias, cols)), ExprKind::Column(c)) = (view_target, &e.kind)
            && c.levels_up == 0
            && c.rt_index == rt
            && c.attnum > 0
            && let Some(col) = cols.iter().find(|col| col.attnum == c.attnum)
        {
            if scope.qualify && !alias.is_empty() {
                format!("{alias}.{}", col.name)
            } else {
                col.name.clone()
            }
        } else if pend.sort_result_exprs.contains(e) {
            render_with_windows(st, e, Scope { below: &[], ..scope }, windows.to_vec())?
        } else {
            render_with_windows(st, e, scope, windows.to_vec())?
        };
        if is_partial_agg && matches!(e.kind, ExprKind::Aggref(_)) {
            text = format!("PARTIAL {text}");
        }
        items.push(text);
    }
    if !items.is_empty() {
        if let NodeKind::Aggregate(a) = &node.kind
            && a.strategy == AggStrategy::Sorted
            && a.grouping_sets.is_none()
        {
            for key in &a.group_keys {
                if !key.any(&mut |x| matches!(x.kind, ExprKind::SubPlan(_))) {
                    continue;
                }
                let text = render_with_windows(st, key, scope, windows.to_vec())?;
                // PG wraps a resjunk SubPlan group key in `GroupAggregate`'s `Output:` (`groupingsets:599,632`).
                let wrapped = if !text.starts_with("((") && (matches!(&key.kind, ExprKind::SubPlan(_)) || !encloses_whole(&text)) {
                    format!("({text})")
                } else {
                    text
                };
                let already = exprs.iter().any(|e| e == key) || items.contains(&wrapped);
                if !already {
                    items.push(wrapped);
                }
            }
        }
        append_seq_scan_extras(st, node, pend, exprs, scope, windows, &mut items)?;
        append_sort_subplan_args(st, node, exprs, &mask, scope, windows, &mut items)?;
        wrap_output_items(st, node, pend, &WrapOutputCtx { exprs, mask: &mask, scope, sc_up, sc_keys }, &mut items);
        let (attr_extras, join_order) = if pend.dml_cols.is_none() && pend.merge_cols.is_none() && !pend.row_change {
            attr_needed_extras(st, node, lvl, exprs, scope.outer, pend.has_parent)
        } else {
            (Vec::new(), None)
        };
        // Track `(rt_index, attnum)` of each base-column item for insertion and join targetlist ordering.
        let mut item_cols: Vec<Option<(u32, i16)>> = exprs
            .iter()
            .filter(|e| !crate::index::is_unread(e) && **e != mask)
            .map(|e| match &e.kind {
                ExprKind::Column(c) if c.levels_up == 0 && !st.computed.contains_key(&(lvl, c.rt_index)) => Some((c.rt_index, c.attnum)),
                _ => None,
            })
            .collect();
        item_cols.resize(items.len(), None);
        if !attr_extras.is_empty() {
            insert_attr_extras(st, node, &attr_extras, scope, windows, &mut items, &mut item_cols)?;
        }
        if let Some(order) = &join_order {
            reorder_join_output_items(&mut items, &item_cols, order);
        }
        props.push(prop_list("Output", items));
    } else if let NodeKind::Project(p) = &node.kind
        && matches!(p.shown, Some(ShownProject::Subquery { .. }))
        && let Some(scan) = &p.scan
        && !pend.filters.is_empty()
    {
        let mut sub_cols: Vec<BoundExpr> = Vec::new();
        for (f, f_lvl) in &pend.filters {
            if *f_lvl != lvl {
                continue;
            }
            f.walk(&mut |x: &BoundExpr| {
                if matches!(&x.kind, ExprKind::Column(c) if c.levels_up == 0 && c.rt_index == scan.rt_index && c.attnum > 0)
                    && !sub_cols.contains(x)
                {
                    sub_cols.push(x.clone());
                }
                true
            });
        }
        if !sub_cols.is_empty() {
            let mut sub_items = Vec::with_capacity(sub_cols.len());
            for col in &sub_cols {
                sub_items.push(render_with_windows(st, col, scope, windows.to_vec())?);
            }
            props.push(prop_list("Output", sub_items));
        }
    } else if pend.dml_cols.is_none() && pend.merge_cols.is_none() && !pend.row_change {
        let (attr_extras, join_order) = attr_needed_extras(st, node, lvl, exprs, scope.outer, pend.has_parent);
        if let Some(prop) = render_attr_needed_output(st, node, &attr_extras, &join_order, scope, windows)? {
            props.push(prop);
        }
    }
    Ok(())
}
