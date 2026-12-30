//! Shown-node EXPLAIN property collection (`node_props`) and per-node-kind formatters.

use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_sql::ir::{BoundExpr, ExprKind};
use pgarbor_types::TypeId;

use super::dml_output::{both_texts, map_expr_to_member};
use super::expr::{
    encloses_whole, hash_cond_text, key_text, merge_cond_text, render_all, render_one, render_with_windows,
    sort_key_text, under_grouping_sets, under_setop_append, window_text, Given, Known, Scope, WindowText,
};
use super::labels::table_function_name;
use super::node_props_output::{push_verbose_output_prop, VerboseOutputCtx};
use super::output::{indexed_expression, outer_join_filter_scope};
use super::props::{
    agg_key_props, all_of, exprs_contain_grouping, is_constant, is_of_this_level, multi_relation, prop_list,
    prop_text, push_filter, push_sampling_prop, Pending, HAS_GROUPING_PROP, INNER_UNIQUE,
};
use crate::agg::key_expr;
use crate::context::PlannerState;
use crate::explain_scan::{only_reads, over_row, terms_level};
use crate::plan::{
    AggSplit, ConflictPlanAction, DistinctNode, DistinctStrategy, IndexScan, ModifyTableNode, NodeKind, PlanNode,
    Prop, PropValue, SortKeySpec,
};

/// The properties of a shown node, in PG `ExplainNode` order: `Output` (VERBOSE), then the node's own
/// properties, then the `Filter` (or `One-Time Filter`) that comes from the Filter nodes above it.
pub(super) fn node_props(
    st: &PlannerState<'_>,
    node: &PlanNode,
    pend: &Pending,
    outer: &[Vec<String>],
    below: &[Known],
    input: &Given,
    windows: &[(BoundExpr, WindowText)],
) -> Result<Vec<Prop>> {
    let verbose = st.ctx.options.verbose;
    let up = verbose || multi_relation(st);
    let level = terms_level(node);
    let reads = only_reads(node);
    let sc_scan = Scope { level, qualify: verbose, outer, below, reads };
    let sc_up = Scope { qualify: up, ..sc_scan };
    // PG deparses the keys of an aggregation as its input has them.
    let sc_keys = Scope { below: &input.under, reads: input.reads, ..sc_up };
    let mut props: Vec<Prop> = Vec::new();
    if verbose {
        push_verbose_output_prop(st, node, pend, &VerboseOutputCtx { level, sc_up, sc_keys, windows }, &mut props)?;
    }
    let pend_all = &pend.filters;
    let (pend_const, pend_var): (Vec<_>, Vec<_>) = pend_all.iter().cloned().partition(|(e, _)| match &node.kind {
        // PG: a pseudoconstant qual may read the levels above (they are parameters here), but nothing volatile.
        NodeKind::Result(_) => !e.any(&mut |x: &BoundExpr| is_of_this_level(x)) && !crate::cte::expr_volatile(e),
        _ => is_constant(e),
    });
    let unique = match &node.kind {
        NodeKind::NestedLoop(n) => Some(n.inner_unique),
        NodeKind::HashJoin(n) => Some(n.inner_unique),
        NodeKind::MergeJoin(n) => Some(n.inner_unique),
        _ => None,
    };
    if let Some(unique) = unique {
        props.push(Prop { key: INNER_UNIQUE.to_string(), value: PropValue::Bool(unique) });
    }
    let ctx = NodePropCtx {
        level,
        below,
        input,
        windows,
        sc_scan,
        sc_up,
        sc_keys,
        pend_all,
        pend_const: &pend_const,
        pend_var: &pend_var,
        verbose,
    };
    push_node_kind_props(st, node, pend, &ctx, &mut props)?;
    Ok(props)
}

struct NodePropCtx<'a> {
    level: u32,
    below: &'a [Known],
    input: &'a Given,
    windows: &'a [(BoundExpr, WindowText)],
    sc_scan: Scope<'a>,
    sc_up: Scope<'a>,
    sc_keys: Scope<'a>,
    pend_all: &'a [(BoundExpr, u32)],
    pend_const: &'a [(BoundExpr, u32)],
    pend_var: &'a [(BoundExpr, u32)],
    verbose: bool,
}

fn push_node_kind_props(
    st: &PlannerState<'_>,
    node: &PlanNode,
    pend: &Pending,
    ctx: &NodePropCtx<'_>,
    props: &mut Vec<Prop>,
) -> Result<()> {
    let NodePropCtx {
        level,
        below: _,
        input,
        windows,
        sc_scan,
        sc_up,
        sc_keys,
        pend_all,
        pend_const,
        pend_var,
        verbose,
    } = *ctx;
    match &node.kind {
        NodeKind::Filter(f) if f.gate => {
            if let Some(text) = all_of(st, &[(f.predicate.clone(), level)], sc_up)? {
                props.push(prop_text("One-Time Filter", text));
            }
            push_filter(st, props, "Filter", None, pend_var, sc_up)?;
        }
        NodeKind::Result(r) => {
            let once: Vec<(BoundExpr, u32)> = r
                .one_time_filter
                .iter()
                .map(|f| (f.clone(), level))
                .chain(pend_const.iter().cloned())
                .collect();
            if let Some(text) = all_of(st, &once, sc_up)? {
                props.push(prop_text("One-Time Filter", text));
            }
            push_filter(st, props, "Filter", None, pend_var, sc_up)?;
        }
        NodeKind::Project(_) => push_filter(st, props, "Filter", None, pend_all, Scope { qualify: true, ..sc_up })?,
        NodeKind::SeqScan(s) => {
            push_sampling_prop(st, props, s.sample.as_deref(), sc_scan)?;
            if let Some(tid) = &s.tid {
                props.push(prop_text("TID Cond", render_one(st, &tid.cond(), sc_scan)?));
            }
            push_filter(st, props, "Filter", s.filter.as_ref(), pend_all, sc_scan)?;
        }
        NodeKind::IndexScan(s) => push_index_scan_props(st, node, s, pend, ctx, props)?,
        NodeKind::BitmapHeapScan(s) => {
            if !s.recheck.is_empty() {
                let text = render_one(st, &BoundExpr::and_all(s.recheck.clone()), sc_scan)?;
                props.push(prop_text("Recheck Cond", text));
            }
            push_filter(st, props, "Filter", s.filter.as_ref(), pend_all, sc_scan)?;
        }
        NodeKind::BitmapIndexScan(s) => {
            // A partial index can be searched for its predicate alone.
            if !s.index_cond.is_empty() {
                let text = render_one(st, &BoundExpr::and_all(s.index_cond.clone()), sc_scan)?;
                props.push(prop_text("Index Cond", text));
            }
        }
        NodeKind::ForeignScan(s) => {
            push_filter(st, props, "Filter", s.filter.as_ref(), pend_all, sc_scan)?;
            for (label, value) in &s.explain {
                props.push(prop_text(label, value.clone()));
            }
            if let Some(size) = s.file_size {
                props.push(prop_text("Foreign File Size", format!("{size} b")));
            }
        }
        NodeKind::VirtualScan(v) => {
            push_sampling_prop(st, props, v.sample.as_deref(), sc_scan)?;
            push_filter(st, props, "Filter", v.filter.as_ref(), pend_all, sc_scan)?;
        }
        NodeKind::ValuesScan(v) => push_filter(st, props, "Filter", v.filter.as_ref(), pend_all, sc_scan)?,
        NodeKind::FunctionScan(f) => {
            if verbose {
                let calls: Vec<BoundExpr> = f.funcs.iter().map(|item| item.expr.clone()).collect();
                let key = if table_function_name(f).is_some() { "Table Function Call" } else { "Function Call" };
                props.push(prop_text(key, render_all(st, &calls, sc_scan)?.join(", ")));
            }
            push_filter(st, props, "Filter", f.filter.as_ref(), pend_all, sc_scan)?;
        }
        NodeKind::CteScan(c) => push_filter(st, props, "Filter", c.filter.as_ref(), pend_all, sc_scan)?,
        NodeKind::WorkTableScan(w) => push_filter(st, props, "Filter", w.filter.as_ref(), pend_all, sc_scan)?,
        NodeKind::TransitionScan(t) => push_filter(st, props, "Filter", t.filter.as_ref(), pend_all, sc_scan)?,
        NodeKind::NestedLoop(n) => {
            if let Some(q) = &n.qual {
                props.push(prop_text("Join Filter", render_one(st, q, sc_up)?));
            }
            let mut filtered_below = Vec::new();
            let sc_filter = outer_join_filter_scope(n.join_type, sc_up, &input.out, &mut filtered_below);
            push_filter(st, props, "Filter", None, pend_all, sc_filter)?;
        }
        NodeKind::HashJoin(h) => {
            if let Some(cond) = hash_cond_text(st, h, sc_up)? {
                props.push(prop_text("Hash Cond", cond));
            }
            if let Some(q) = &h.qual {
                props.push(prop_text("Join Filter", render_one(st, q, sc_up)?));
            }
            let mut filtered_below = Vec::new();
            let sc_filter = outer_join_filter_scope(h.join_type, sc_up, &input.out, &mut filtered_below);
            push_filter(st, props, "Filter", None, pend_all, sc_filter)?;
        }
        NodeKind::MergeJoin(m) => {
            if let Some(cond) = merge_cond_text(st, m, sc_up)? {
                props.push(prop_text("Merge Cond", cond));
            }
            if let Some(q) = &m.qual {
                props.push(prop_text("Join Filter", render_one(st, q, sc_up)?));
            }
            let mut filtered_below = Vec::new();
            let sc_filter = outer_join_filter_scope(m.join_type, sc_up, &input.out, &mut filtered_below);
            push_filter(st, props, "Filter", None, pend_all, sc_filter)?;
        }
        NodeKind::Aggregate(a) => {
            // When a single partitioned table is pruned to a dummy Result (`One-Time Filter: false`),
            // PG has no expanded child RTEs, so unqualified `Group Key: c` is printed.
            let dummy_single = matches!(
                &a.input.kind,
                NodeKind::Result(r) if r.one_time_filter.as_ref().is_some_and(BoundExpr::is_false_const)
            ) && !st.ctx.options.verbose
                && st.range_names.iter().map(|l| l.len()).sum::<usize>() <= 1;
            let sc_agg_keys = if dummy_single { Scope { qualify: false, ..sc_keys } } else { sc_keys };
            agg_key_props(st, props, a, sc_agg_keys)?;
            if a.aggs.is_empty() && !a.group_keys.is_empty() && a.grouping_sets.is_none() {
                let mut visited = Vec::new();
                let out_has = pend.output.as_ref().is_some_and(|(exprs, _)| exprs_contain_grouping(st, exprs, &mut visited));
                if out_has || exprs_contain_grouping(st, &node.vars, &mut visited) {
                    props.push(Prop { key: HAS_GROUPING_PROP.to_string(), value: PropValue::Bool(true) });
                }
            }
            // The parts below a final step hand on states, so its aggregates are not columns of its input.
            let sc_having = if a.split == AggSplit::Final { Scope { below: &[], ..sc_up } } else { sc_up };
            push_filter(st, props, "Filter", a.having.as_ref(), pend_all, sc_having)?;
        }
        NodeKind::WindowAgg(w) => {
            // PG deparses a key in the input node's terms: a key the input computes itself has one pair of
            // parentheses, one it only passes on from further down has two.
            let computes = node.children().first().is_some_and(|c| {
                use NodeKind as K;
                matches!(c.kind, K::SeqScan(_) | K::IndexScan(_) | K::BitmapHeapScan(_) | K::ForeignScan(_) | K::VirtualScan(_) | K::ValuesScan(_) | K::FunctionScan(_) | K::CteScan(_) | K::Result(_) | K::Project(_) | K::Aggregate(_))
            });
            let sc_window = if computes { Scope { below: &input.under, ..sc_up } } else { sc_up };
            props.push(prop_text("Window", window_text(st, w, sc_window)?));
            if let Some(run) = &w.run_condition {
                let text = render_with_windows(st, run, sc_up, windows.to_vec())?;
                props.push(prop_text("Run Condition", text));
            }
            // The functions of the windows below are columns of the input, shown in parentheses.
            push_filter(st, props, "Filter", w.filter.as_ref(), pend_all, sc_up)?;
        }
        NodeKind::Memoize(m) => {
            let keys = render_all(st, &m.keys, Scope { qualify: true, ..sc_up })?;
            // PostgreSQL shows the keys as one text in every format.
            props.push(Prop { key: "Cache Key".to_string(), value: PropValue::Text(keys.join(", ")) });
            let mode = if m.binary { "binary" } else { "logical" };
            props.push(Prop { key: "Cache Mode".to_string(), value: PropValue::Text(mode.to_string()) });
        }
        NodeKind::Sort(s) => {
            if !s.keys.is_empty() {
                let mut items: Vec<String> = Vec::with_capacity(s.keys.len());
                // The keys that the input is sorted by are shown without their direction.
                let mut presorted: Vec<String> = Vec::with_capacity(s.presorted);
                let wrap_const = pend.wrap_const_sort || under_setop_append(&s.input) || under_grouping_sets(&s.input);
                for (i, k) in s.keys.iter().enumerate() {
                    let mapped_key = if !pend.merge_sort_exprs.is_empty() {
                        map_expr_to_member(node, &k.expr).map(|expr| SortKeySpec { expr, ..k.clone() })
                    } else {
                        None
                    };
                    let key_ref = mapped_key.as_ref().unwrap_or(k);
                    items.push(sort_key_text(st, key_ref, sc_up, wrap_const)?);
                    if i < s.presorted {
                        let bare = if let ExprKind::Collate(c) = &key_ref.expr.kind { &c.arg } else { &key_ref.expr };
                        presorted.push(key_text(st, bare, sc_up)?);
                    }
                }
                props.push(prop_list("Sort Key", items));
                if !presorted.is_empty() {
                    props.push(prop_list("Presorted Key", presorted));
                }
            }
            push_filter(st, props, "Filter", None, pend_all, sc_up)?;
        }
        NodeKind::Append(a) if !a.merge.is_empty() => {
            // Non-setop Merge Append keys are already in parent terms; don't substitute child-join
            // `Known` aliases/parens from `a.children.first()` (PG `partition_join:838`).
            let setop = a.rels.is_empty() || a.children.first().is_some_and(|first| st.setop_inputs.contains_key(&terms_level(first)));
            let sc_merge = if setop { sc_up } else { Scope { below: &[], ..sc_up } };
            let items = a.merge.iter().map(|k| sort_key_text(st, k, sc_merge, false)).collect::<Result<Vec<_>>>()?;
            props.push(prop_list("Sort Key", items));
            push_filter(st, props, "Filter", None, pend_all, sc_up)?;
        }
        NodeKind::Distinct(d) => push_distinct_props(st, d, sc_keys, sc_up, pend_all, props)?,
        NodeKind::ModifyTable(m) => push_modify_table_props(st, m, sc_up, pend_all, props)?,
        _ => push_filter(st, props, "Filter", None, pend_all, sc_up)?,
    }
    Ok(())
}

fn push_index_scan_props(
    st: &PlannerState<'_>,
    node: &PlanNode,
    s: &IndexScan,
    pend: &Pending,
    ctx: &NodePropCtx<'_>,
    props: &mut Vec<Prop>,
) -> Result<()> {
    let NodePropCtx { level, below, sc_scan, pend_all, .. } = *ctx;
    // An Index Only Scan reads an indexed expression from the index, which PG shows as a column of the index
    // that is not a `Var`: in parentheses.
    let mut read = below.to_vec();
    if s.index_only.is_some() {
        let order_by = s.method.iter().flat_map(|m| &m.order_by);
        for key in s.index_cond.iter().chain(order_by).filter_map(indexed_expression) {
            let (bare, qualified) = both_texts(st, key, sc_scan, &[])?;
            read.push(Known { level, expr: key.clone(), bare: format!("({bare})"), qualified: format!("({qualified})") });
        }
    }
    let sc_cond = Scope { below: &read, ..sc_scan };
    if !s.index_cond.is_empty() {
        let mut conds = s.index_cond.clone();
        if let Some((_, scan_rt)) = crate::explain_names::scanned_table(node) {
            crate::qual_order::order_index_cond(st.ctx.env, scan_rt, &mut conds, &mut [], pend.in_nestloop_inner);
        }
        // PG `equivclass.c:578`: `canonicalize_ec_expression` wraps a `text` Var/Column
        // equated to a `name` Var/Column (`nameeqtext`, op 254) in a `RelabelType` to
        // match the EC's `C` collation, and `ruleutils.c` prints it (`subselect:3126`).
        for cond in &mut conds {
            if let ExprKind::Op(o) = &mut cond.kind
                && o.op.op == 254
                && o.args.len() == 2
                && matches!(&pgarbor_sql::predicate::strip_relabel(&o.args[0]).kind, ExprKind::Column(_))
                && matches!(&pgarbor_sql::predicate::strip_relabel(&o.args[1]).kind, ExprKind::Column(_) | ExprKind::OuterRef(_))
                && o.args[1].ty.oid == pgarbor_types::oids::TEXT
            {
                let arg = std::mem::replace(&mut o.args[1], BoundExpr::bool_const(false));
                let plan = pgarbor_types::cast::CastPlan {
                    from: TypeId::TEXT,
                    to: TypeId::TEXT,
                    context: pgarbor_types::cast::CastContext::Implicit,
                    steps: vec![pgarbor_types::cast::CastStep::Relabel],
                };
                o.args[1] = BoundExpr {
                    collation: arg.collation,
                    ..BoundExpr::new(
                        ExprKind::Cast(Box::new(pgarbor_sql::ir::CastExpr {
                            arg,
                            plan,
                            form: pgarbor_sql::ir::CoercionForm::Explicit,
                        })),
                        TypeId::TEXT,
                    )
                };
            }
        }
        let text = render_one(st, &BoundExpr::and_all(conds), sc_cond)?;
        props.push(prop_text("Index Cond", text));
    }
    if let Some(m) = s.method.as_ref().filter(|m| !m.order_by.is_empty()) {
        let texts = m.order_by.iter().map(|e| render_one(st, e, sc_cond)).collect::<Result<Vec<_>>>()?;
        props.push(prop_text("Order By", texts.join(", ")));
    }
    push_filter(st, props, "Filter", s.filter.as_ref(), pend_all, sc_scan)
}

fn push_distinct_props(
    st: &PlannerState<'_>,
    d: &DistinctNode,
    sc_keys: Scope<'_>,
    sc_up: Scope<'_>,
    pend_all: &[(BoundExpr, u32)],
    props: &mut Vec<Prop>,
) -> Result<()> {
    // Hashed: the keys are the grouping keys. Sorted (`Unique`): PG never prints `Group Key`.
    if matches!(d.strategy, DistinctStrategy::Hashed) {
        let mut items: Vec<String> = Vec::with_capacity(d.key_slots.len());
        for slot in &d.key_slots {
            let e = match d.input.vars.get(*slot as usize) {
                Some(e) => e,
                None => return Err(PgError::new(SqlState::INTERNAL_ERROR, "could not deparse variable")),
            };
            // PG deparses the key as the input has it: in parentheses only when the input passes it up from
            // below ([`Known`]), as an `Append` does with what its members compute. A constant stays one
            // above a scan or an inheritance tree (PG `fix_upper_expr`); above the members of a set
            // operation it is a column of theirs.
            // EXPLAIN shows no node for a projection: what it computes is of the node below it.
            let mut source: &PlanNode = &d.input;
            while let NodeKind::Project(p) = &source.kind {
                if p.shown.is_some() {
                    break;
                }
                source = &p.input;
            }
            let constant = matches!(e.kind, ExprKind::Const(_));
            let passed_up = match &source.kind {
                NodeKind::Append(a) => !constant || a.rels.is_empty(),
                _ => false,
            };
            let mut text = render_one(st, e, sc_keys)?;
            let column = matches!(key_expr(st, e).kind, ExprKind::Column(_) | ExprKind::InputRef(_));
            if passed_up
                && !column
                && !encloses_whole(&text)
                && (constant || !sc_keys.below.iter().any(|k| k.level == sc_keys.level && k.expr == *e))
            {
                text = format!("({text})");
            }
            items.push(text);
        }
        if !items.is_empty() {
            props.push(prop_list("Group Key", items));
        }
    }
    push_filter(st, props, "Filter", None, pend_all, sc_up)
}

fn push_modify_table_props(
    st: &PlannerState<'_>,
    m: &ModifyTableNode,
    sc_up: Scope<'_>,
    pend_all: &[(BoundExpr, u32)],
    props: &mut Vec<Prop>,
) -> Result<()> {
    if let Some(ins) = &m.insert
        && let Some(cs) = &ins.on_conflict
    {
        let resolution = match &cs.action {
            ConflictPlanAction::DoNothing => "NOTHING",
            ConflictPlanAction::DoUpdate { .. } => "UPDATE",
        };
        props.push(prop_text("Conflict Resolution", resolution.to_string()));
        if !cs.arbiter_indexes.is_empty() {
            let mut names: Vec<String> = Vec::with_capacity(cs.arbiter_indexes.len());
            for oid in &cs.arbiter_indexes {
                match st.ctx.env.snapshot().index(*oid) {
                    Some(index) => names.push(index.name.clone()),
                    None => {
                        return Err(PgError::new(SqlState::INTERNAL_ERROR, "arbiter index not found"));
                    }
                }
            }
            props.push(prop_list("Conflict Arbiter Indexes", names));
        }
        if let ConflictPlanAction::DoUpdate { where_: Some(w), .. } = &cs.action {
            let row = st.dml_rows.get(&sc_up.level).map(|r| r.conflict_row(&m.target)).unwrap_or_default();
            let read = crate::explain_rows::name_whole_rows(over_row(w, &row), row.len() / 2);
            props.push(prop_text("Conflict Filter", render_one(st, &read, sc_up)?));
        }
    }
    push_filter(st, props, "Filter", None, pend_all, sc_up)
}
