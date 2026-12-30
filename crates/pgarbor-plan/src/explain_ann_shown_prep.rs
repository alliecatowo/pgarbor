//! Pre- and post-pass helpers extracted from `ann_shown`.

use pgarbor_common::Result;
use pgarbor_sql::ir::{BoundExpr, ExprKind};

use super::dml_output::{both_texts, columns_of, is_plain_scan};
use super::expr::{encloses_whole, render_all, render_one, Known, Scope, WindowText};
use super::output::{hash_output, reorder_hash_scan_output};
use super::props::{Pending, HASH_OUTPUT};
use crate::context::PlannerState;
use crate::explain_scan::{over_input, terms_level, Term};
use crate::plan::{NodeKind, PlanNode, Prop, PropValue, ShownProject};

pub(super) fn should_push_gather_target(st: &PlannerState<'_>, node: &PlanNode, pend: &Pending) -> bool {
    match &node.kind {
        NodeKind::Gather(g) => is_plain_scan(&g.input) && pend.output.as_ref().is_some_and(|(exprs, _)| {
            let check = |y: &BoundExpr| {
                matches!(y.kind, ExprKind::SubLink(_) | ExprKind::SubPlan(_))
                    || crate::parallel::node_hazard(st, y) != crate::parallel::Hazard::Safe
            };
            exprs.iter().all(|e| !e.any(&mut |x| {
                let resolved = match &x.kind {
                    ExprKind::InputRef(i) => g.input.vars.get(*i as usize),
                    _ => None,
                };
                check(x) || resolved.is_some_and(|t| t.any(&mut |y| check(y)))
            }))
        }),
        _ => false,
    }
}

pub(super) fn collect_join_extra_cols(node: &PlanNode) -> Vec<BoundExpr> {
    match &node.kind {
        NodeKind::NestedLoop(n) => n.qual.iter().flat_map(|q| columns_of(std::slice::from_ref(q))).collect(),
        NodeKind::HashJoin(h) => columns_of(&h.outer_keys)
            .into_iter()
            .chain(columns_of(&h.inner_keys))
            .chain(h.qual.iter().flat_map(|q| columns_of(std::slice::from_ref(q))))
            .collect(),
        NodeKind::MergeJoin(mj) => mj
            .left_keys
            .iter()
            .chain(&mj.right_keys)
            .flat_map(|k| columns_of(std::slice::from_ref(&k.expr)))
            .chain(mj.qual.iter().flat_map(|q| columns_of(std::slice::from_ref(q))))
            .collect(),
        _ => Vec::new(),
    }
}

pub(super) fn collect_ps_gather_order(st: &PlannerState<'_>, node: &PlanNode) -> Option<(Vec<BoundExpr>, Vec<BoundExpr>)> {
    let NodeKind::ProjectSet(ps) = &node.kind else {
        return None;
    };
    if !st.ctx.options.verbose {
        return None;
    }
    let mut cur = &ps.input;
    while let NodeKind::Project(p) = &cur.kind && p.shown.is_none() {
        cur = &p.input;
    }
    let NodeKind::Gather(g) = &cur.kind else {
        return None;
    };
    if g.merge.is_empty() || cur.vars.len() < 2 {
        return None;
    }
    let mut res_cur = &g.input;
    while let NodeKind::Project(p) = &res_cur.kind && p.shown.is_none() {
        res_cur = &p.input;
    }
    let sort_cur = match &res_cur.kind {
        NodeKind::Project(p) if p.shown == Some(ShownProject::Result) => {
            let mut s = &p.input;
            while let NodeKind::Project(hp) = &s.kind && hp.shown.is_none() {
                s = &hp.input;
            }
            s
        }
        _ => res_cur,
    };
    let NodeKind::Sort(s) = &sort_cur.kind else {
        return None;
    };
    if s.keys.is_empty() {
        return None;
    }
    // Query target order: columns in order of first appearance in ProjectSet exprs,
    // followed by any remaining resjunk sort columns (`select_parallel:1254`).
    let mut query_order: Vec<BoundExpr> = Vec::new();
    for e in &ps.exprs {
        for c in columns_of(std::slice::from_ref(&over_input(e, &ps.input))) {
            if cur.vars.contains(&c) && !query_order.contains(&c) {
                query_order.push(c);
            }
        }
    }
    for v in &cur.vars {
        if !query_order.contains(v) {
            query_order.push(v.clone());
        }
    }
    // Sort order: sort keys first, then remaining columns.
    let mut sort_order: Vec<BoundExpr> = Vec::new();
    for k in &s.keys {
        let ke = over_input(&k.expr, &s.input);
        if cur.vars.contains(&ke) && !sort_order.contains(&ke) {
            sort_order.push(ke);
        }
    }
    for v in &query_order {
        if !sort_order.contains(v) {
            sort_order.push(v.clone());
        }
    }
    (query_order != sort_order).then_some((query_order, sort_order))
}

pub(super) fn collect_sort_append_extra(st: &PlannerState<'_>, node: &PlanNode) -> Option<Vec<BoundExpr>> {
    let NodeKind::Sort(s) = &node.kind else {
        return None;
    };
    if !st.ctx.options.verbose {
        return None;
    }
    let mut cur = &s.input;
    let is_result = matches!(&cur.kind, NodeKind::Project(p) if p.shown == Some(ShownProject::Result));
    if !is_result {
        return None;
    }
    if let NodeKind::Project(p) = &cur.kind {
        cur = &p.input;
    }
    while let NodeKind::Project(p) = &cur.kind
        && p.shown.is_none()
    {
        cur = &p.input;
    }
    if !matches!(&cur.kind, NodeKind::Append(a) if a.merge.is_empty() && !a.rels.is_empty()) {
        return None;
    }
    let extra: Vec<BoundExpr> = s
        .keys
        .iter()
        .filter(|k| !matches!(pgarbor_sql::predicate::strip_relabel(&k.expr).kind, ExprKind::Column(_) | ExprKind::Const(_)))
        .map(|k| k.expr.clone())
        .collect();
    (!extra.is_empty()).then_some(extra)
}

pub(super) fn collect_merge_append_exprs(st: &PlannerState<'_>, node: &PlanNode) -> Vec<BoundExpr> {
    match &node.kind {
        NodeKind::Append(a)
            if st.ctx.options.verbose
                && !a.merge.is_empty()
                && !a.rels.is_empty()
                && a.children
                    .first()
                    .is_some_and(|first| !st.setop_inputs.contains_key(&terms_level(first))) =>
        {
            a.merge
                .iter()
                .filter(|k| !matches!(pgarbor_sql::predicate::strip_relabel(&k.expr).kind, ExprKind::Column(_) | ExprKind::Const(_)))
                .map(|k| k.expr.clone())
                .collect()
        }
        _ => Vec::new(),
    }
}

pub(super) fn collect_agg_subplan_cols(node: &PlanNode, pend: &Pending) -> Vec<BoundExpr> {
    let mut agg_subplan_cols = pend.ancestor_subplan_cols.clone();
    if let NodeKind::Aggregate(a) = &node.kind {
        let mut collect = |e: &BoundExpr| {
            e.walk(&mut |x: &BoundExpr| {
                if let ExprKind::SubPlan(sp) = &x.kind {
                    for arg in &sp.args {
                        if matches!(&arg.kind, ExprKind::Column(c) if c.levels_up == 0 && c.attnum > 0)
                            && !agg_subplan_cols.contains(arg)
                        {
                            agg_subplan_cols.push(arg.clone());
                        }
                    }
                }
                true
            });
        };
        if let Some((exprs, _)) = &pend.output {
            for e in exprs {
                collect(e);
            }
        }
        for key in &a.group_keys {
            collect(key);
        }
        for agg in &a.aggs {
            for arg in &agg.args {
                collect(arg);
            }
            if let Some(f) = &agg.filter {
                collect(f);
            }
        }
        if let Some(f) = &a.having {
            collect(f);
        }
    }
    agg_subplan_cols
}

pub(super) fn render_nl_inner_params(
    st: &PlannerState<'_>,
    params: &[BoundExpr],
    relabeled_params: &[bool],
    level: u32,
    outer: &[Vec<String>],
    under: &[Known],
) -> Result<Vec<String>> {
    let scope = Scope { level, qualify: true, outer, below: under, reads: false };
    let mut texts = render_all(st, params, scope)?;
    for ((slot, p), &relabeled) in texts.iter_mut().zip(params).zip(relabeled_params) {
        // `values_of` wraps non-Var `outer.vars` entries in extra parens for Sort/Group keys;
        // NestLoopParam expressions referencing them keep single outer parens (PG `partition_join:1304`).
        if matches!(p.kind, ExprKind::Op(_))
            && slot.starts_with("((")
            && under.iter().any(|k| k.level == level && k.expr == *p)
        {
            let plain = Scope { below: &[], ..scope };
            if let Ok(unwrapped) = render_one(st, p, plain) {
                *slot = unwrapped;
            }
        }
        // A constant `PlaceHolderVar` (`Computed` column) passed as a NestLoopParam keeps
        // its PHV parentheses inside inner expressions (`join:4757, 4783`: `((1) > t1.f1)`).
        if !relabeled
            && !encloses_whole(slot)
            && let ExprKind::Column(c) = &p.kind
            && c.levels_up == 0
            && st
                .computed
                .get(&(level, c.rt_index))
                .is_some_and(|comp| comp.exprs.iter().any(|(a, e)| *a == c.attnum && matches!(e.kind, ExprKind::Const(_))))
        {
            *slot = format!("({slot})");
        }
        if relabeled && !slot.ends_with("::text") {
            *slot = format!("({slot})::text");
        }
    }
    Ok(texts)
}

pub(super) struct AppendInputScope<'a> {
    pub level: u32,
    pub qualify: bool,
    pub outer: &'a [Vec<String>],
    pub under: &'a [Known],
    pub reads: bool,
    pub windows: &'a [(BoundExpr, WindowText)],
}

pub(super) fn record_append_names(
    st: &PlannerState<'_>,
    node: &PlanNode,
    input: AppendInputScope<'_>,
    under: &mut Vec<Known>,
) -> Result<()> {
    let NodeKind::Append(a) = &node.kind else {
        return Ok(());
    };
    // The first input that is read gives the names, also where the first one of the query is not. Each input is a query
    // level of its own.
    if let Some(first) = a.children.first() {
        let scope = Scope {
            level: terms_level(first),
            qualify: input.qualify,
            outer: input.outer,
            below: input.under,
            reads: input.reads,
        };
        let mut named: Vec<Known> = Vec::new();
        let setop = a.rels.is_empty() || st.setop_inputs.contains_key(&terms_level(first));
        for (v, e) in node.vars.iter().zip(&first.vars) {
            if (!setop && e == v) || matches!(v.kind, ExprKind::Column(_)) || (!setop && matches!(v.kind, ExprKind::Const(_))) {
                continue;
            }
            let (bare, qualified) = match under.iter().find(|k| k.expr == *e) {
                Some(known) => (known.bare.clone(), known.qualified.clone()),
                None => match both_texts(st, e, scope, input.windows)? {
                    texts if matches!(e.kind, ExprKind::Column(_)) => texts,
                    (bare, qualified) => (format!("({bare})"), format!("({qualified})")),
                },
            };
            named.push(Known { level: input.level, expr: v.clone(), bare, qualified });
        }
        under.retain(|k| !named.iter().any(|n| n.level == k.level && n.expr == k.expr));
        under.extend(named);
    }
    Ok(())
}

pub(super) fn record_dummy_cte_scan_terms(st: &mut PlannerState<'_>, node: &PlanNode, pend: &Pending, level: u32) {
    if matches!(&node.kind, NodeKind::Result(r) if r.one_time_filter.as_ref().is_some_and(BoundExpr::is_false_const))
        && pend.scans.is_empty()
        && let Some(cur) = st.range_names.get(level as usize)
        && cur.len() == 1
        && let Some(next) = st.range_names.get(level as usize + 1)
        && next.len() == 1
        && cur[0].1.len() == next[0].1.len()
        && !cur[0].1.is_empty()
        && !st.ctes.is_empty()
        && st.ctes.iter().any(|c| c.name == next[0].0)
        && !st.scan_terms.contains_key(&(level, 1))
    {
        // An inlined pass-through CTE (`cte2(c) AS (SELECT * FROM cte)`) eliminated under
        // `WHERE false` loses its `HiddenScan`, so record the underlying materialized CTE's
        // name so `Output: (cte.c).f1` matches PG 18.7's pulled-up range entry.
        let cte_name = &next[0].0;
        let terms: Vec<Option<Term>> = next[0]
            .1
            .iter()
            .map(|col| {
                Some(Term {
                    bare: col.clone(),
                    qualified: format!("{cte_name}.{col}"),
                    simple: true,
                    merged: true,
                })
            })
            .collect();
        st.scan_terms.insert((level, 1), terms);
    }
}

/// MIN and MAX answered by InitPlans: compute before `node_props` so a `Result` root shows
/// `(InitPlan 1).col1` instead of the replaced aggregate expression (`inherit:1752`).
pub(super) fn collect_answered_initplans(
    st: &PlannerState<'_>,
    node: &PlanNode,
    level: u32,
    scope_pre: Scope<'_>,
    windows: &[(BoundExpr, WindowText)],
) -> Result<(Vec<Known>, Vec<Known>)> {
    let mut answered: Vec<Known> = Vec::new();
    let mut answered_out: Vec<Known> = Vec::new();
    if let NodeKind::Result(r) = &node.kind {
        for (var, expr) in node.vars.iter().zip(&r.exprs) {
            let aggregates = var.any(&mut |e| matches!(e.kind, ExprKind::Aggref(_)));
            if aggregates && expr.any(&mut |e| matches!(e.kind, ExprKind::SubPlan(_))) {
                let (bare, qualified) = both_texts(st, expr, scope_pre, windows)?;
                answered_out.push(Known {
                    level,
                    expr: var.clone(),
                    bare: format!("({bare})"),
                    qualified: format!("({qualified})"),
                });
                // A `Group Key` above is named as the input of the node has it (`node_props`): a lone parameter brings
                // its own parentheses there, and PostgreSQL adds none.
                let lone = matches!(expr.kind, ExprKind::SubPlan(_));
                let wrap = |text: String| if lone { text } else { format!("({text})") };
                answered.push(Known { level, expr: var.clone(), bare: wrap(bare), qualified: wrap(qualified) });
            }
        }
    }
    Ok((answered, answered_out))
}

pub(super) fn apply_hash_join_output(
    st: &PlannerState<'_>,
    node: &mut PlanNode,
    pend: &Pending,
    scope: Scope<'_>,
    props: &mut Vec<Prop>,
) -> Result<()> {
    if let NodeKind::HashJoin(h) = &mut node.kind
        && st.ctx.options.verbose
    {
        let parent_out = pend.output.as_ref().map(|(exprs, _)| exprs.as_slice()).unwrap_or(&node.vars);
        let ordered_outer = reorder_hash_scan_output(&mut h.outer, parent_out, &h.outer_keys, &h.inner_keys, h.qual.as_ref());
        let ordered_inner = reorder_hash_scan_output(&mut h.inner, parent_out, &h.outer_keys, &h.inner_keys, h.qual.as_ref());
        let _ = ordered_outer;
        if let Some(items) = ordered_inner {
            props.push(Prop { key: HASH_OUTPUT.into(), value: PropValue::List(items) });
        } else {
            let mut inner_n = &h.inner;
            while let NodeKind::Project(p) = &inner_n.kind && p.shown.is_none() {
                inner_n = &p.input;
            }
            let inner_is_join = matches!(&inner_n.kind, NodeKind::NestedLoop(_) | NodeKind::HashJoin(_) | NodeKind::MergeJoin(_));
            props.extend(hash_output(st, &h.inner, scope, pend.dml_cols.is_some() || pend.merge_cols.is_some() || inner_is_join)?);
        }
    }
    Ok(())
}
