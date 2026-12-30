//! Property-building helpers, plan flags, subplan ref collection, and annotation state structs.

use pgarbor_common::{PgError, Result};
use pgarbor_sql::ir::{BoolOp, BoundExpr, ExprKind, SubLinkKind, SubPlanRef};

use super::expr::{encloses_whole, render_all, render_one, sort_key_text, Scope};
use crate::agg::key_expr;
use crate::context::PlannerState;
use crate::plan::{
    AggStrategy, AggregateNode, ConflictPlanAction, MergePlanActionKind, NodeKind, PlanNode, Prop, PropValue,
    SortKeySpec,
};

/// Group keys of an Aggregate (PG `show_agg_keys`). Grouping sets print one property per set:
/// `Hash Key` when hashed, `Group Key` otherwise; the empty set prints `()`.
pub(super) fn agg_key_props(st: &PlannerState<'_>, props: &mut Vec<Prop>, a: &AggregateNode, sc: Scope<'_>) -> Result<()> {
    let mut source: &PlanNode = &a.input;
    while let NodeKind::Project(p) = &source.kind {
        if p.shown.is_some() {
            break;
        }
        source = &p.input;
    }
    let sorted = matches!(source.kind, NodeKind::Sort(_));
    let wrap_const_group = sorted && a.grouping_sets.is_some();
    // PG deparses a key as the input has it: a `Sort` passes up what was computed below it.
    let key_text = |st: &PlannerState<'_>, e: &BoundExpr| -> Result<String> {
        let text = render_one(st, e, sc)?;
        let kind = &key_expr(st, e).kind;
        let is_const = matches!(kind, ExprKind::Const(_));
        let computed = !matches!(kind, ExprKind::Column(_) | ExprKind::InputRef(_) | ExprKind::Const(_));
        let wrap = (sorted && computed && !sc.below.iter().any(|k| k.level == sc.level && k.expr == *e))
            || (wrap_const_group && is_const && !encloses_whole(&text));
        Ok(if wrap { format!("({text})") } else { text })
    };
    if let Some(sets) = &a.grouping_sets {
        let render = |st: &PlannerState<'_>, set: &[usize]| -> Result<Vec<String>> {
            let mut items = Vec::with_capacity(set.len());
            for idx in set.iter().filter(|i| !a.dependent.contains(i)) {
                let e = a.group_keys.get(*idx).ok_or_else(|| PgError::internal("grouping set refers to a missing key"))?;
                items.push(key_text(st, e)?);
            }
            Ok(items)
        };
        let mut rest = sets.as_slice();
        let mut first_sorted = true;
        for rollup in &a.rollups {
            let (here, after) = rest.split_at(rollup.sets.min(rest.len()));
            rest = after;
            let mut indent = "";
            if !rollup.hashed && !std::mem::replace(&mut first_sorted, false) && !rollup.keys.is_empty() {
                let mut items = Vec::with_capacity(rollup.keys.len());
                // The node's keys are the ones that can be printed: they read its input.
                for (k, m) in rollup.keys.iter().zip(here.first().into_iter().flatten()) {
                    let expr = a.group_keys.get(*m).ok_or_else(|| PgError::internal("grouping set refers to a missing key"))?;
                    let text = sort_key_text(st, &SortKeySpec { expr: expr.clone(), ..k.clone() }, sc, false)?;
                    items.push(text.replacen(&render_one(st, expr, sc)?, &key_text(st, expr)?, 1));
                }
                props.push(prop_list("Sort Key", items));
                indent = "  ";
            }
            let name = format!("{indent}{}", if rollup.hashed { "Hash Key" } else { "Group Key" });
            for set in here {
                if set.is_empty() {
                    props.push(prop_text(&name, "()".to_string()));
                } else {
                    props.push(prop_list(&name, render(st, set)?));
                }
            }
        }
        // Without keys all sets are empty.
        if a.rollups.is_empty() {
            for _ in sets {
                props.push(prop_text("Group Key", "()".to_string()));
            }
        }
    } else if !a.group_keys.is_empty() {
        let skip_single_initplan = a.strategy == AggStrategy::Sorted
            && a.aggs.is_empty()
            && a.group_keys.len() == 1
            && matches!(&a.group_keys[0].kind, ExprKind::SubPlan(sp)
                if st.subplans.get(sp.plan_id as usize).is_some_and(|d| d.is_initplan && !matches!(d.kind, SubLinkKind::Any | SubLinkKind::All)));
        if skip_single_initplan {
            return Ok(());
        }
        let mut items: Vec<String> = Vec::with_capacity(a.group_keys.len());
        let stored: Vec<usize> = (0..a.group_keys.len()).collect();
        let sequence = if a.key_order.is_empty() { &stored } else { &a.key_order };
        for i in sequence.iter().filter(|i| !a.dependent.contains(i)) {
            let e = a.group_keys.get(*i).ok_or_else(|| PgError::internal("group key order names a missing key"))?;
            items.push(key_text(st, e)?);
        }
        if !items.is_empty() {
            props.push(prop_list("Group Key", items));
        }
    }
    Ok(())
}

/// Text shows it only if it is true, and with VERBOSE.
pub(crate) const INNER_UNIQUE: &str = "Inner Unique";

pub(super) fn prop_text(key: &str, text: String) -> Prop {
    Prop { key: key.to_string(), value: PropValue::Text(text) }
}

/// What [`hash_output`] leaves with the join for the node that only the printed plan has.
pub(crate) const HASH_OUTPUT: &str = "Hash Output";

/// Internal marker set on a sorted `Aggregate` node without aggrefs when `GROUPING(...)` appears
/// in its output or a subplan referencing it, so `node_label` prints `GroupAggregate` instead of `Group`.
pub(crate) const HAS_GROUPING_PROP: &str = "Has Grouping";

/// Internal marker listing CTE IDs (as decimal strings) to attach to a shown node in `explain_fmt`,
/// so CTEs defined inside an unmerged subquery (e.g. `with:2950`) render on that subquery's root node.
pub(crate) const ATTACH_CTES_PROP: &str = "Attach CTEs";

pub(super) fn exprs_contain_grouping(st: &PlannerState<'_>, exprs: &[BoundExpr], visited: &mut Vec<u32>) -> bool {
    let mut found = false;
    let mut sub_ids = Vec::new();
    for e in exprs {
        e.walk(&mut |x: &BoundExpr| {
            match &x.kind {
                ExprKind::Grouping(_) => found = true,
                ExprKind::SubPlan(sp) => sub_ids.push(sp.plan_id),
                _ => {}
            }
            !found
        });
        if found {
            return true;
        }
    }
    for id in sub_ids {
        if visited.contains(&id) {
            continue;
        }
        visited.push(id);
        if let Some(def) = st.subplans.iter().find(|d| d.id == id)
            && node_contains_grouping(st, &def.plan, visited) {
                return true;
            }
    }
    false
}

fn node_contains_grouping(st: &PlannerState<'_>, node: &PlanNode, visited: &mut Vec<u32>) -> bool {
    let mut exprs = Vec::new();
    crate::setrefs::collect_exprs(&node.kind, &mut exprs);
    let owned: Vec<BoundExpr> = exprs.into_iter().cloned().chain(node.vars.iter().cloned()).collect();
    if exprs_contain_grouping(st, &owned, visited) {
        return true;
    }
    node.children().into_iter().any(|c| node_contains_grouping(st, c, visited))
}

pub(super) fn prop_list(key: &str, items: Vec<String>) -> Prop {
    Prop { key: key.to_string(), value: PropValue::List(items) }
}

/// A predicate is constant when it references no column, aggregate, window, sub-plan or parameter of a
/// row (PG puts such quals on a Result as `One-Time Filter`).
pub(super) fn is_constant(e: &BoundExpr) -> bool {
    !e.any(&mut |x: &BoundExpr| matches!(x.kind, ExprKind::OuterRef(_)) || is_of_this_level(x))
}

/// Whether `x` itself reads a row of its own query level, or runs a sub-select.
pub(super) fn is_of_this_level(x: &BoundExpr) -> bool {
        match &x.kind {
            ExprKind::Column(c) => c.levels_up == 0,
            _ => matches!(
            x.kind,
            ExprKind::InputRef(_)
                | ExprKind::Aggref(_)
                | ExprKind::WindowFunc(_)
                | ExprKind::SubPlan(_)
                | ExprKind::SubLink(_)
                | ExprKind::Grouping(_)
            ),
        }
}

/// Appends one `key: value` property whose value is `own AND pending...` (nothing when both are empty). Each pending
/// condition is written in the terms of its query level.
pub(super) fn push_filter(
    st: &PlannerState<'_>,
    props: &mut Vec<Prop>,
    key: &str,
    own: Option<&BoundExpr>,
    pending: &[(BoundExpr, u32)],
    sc: Scope<'_>,
) -> Result<()> {
    let all: Vec<(BoundExpr, u32)> = own.map(|e| (e.clone(), sc.level)).into_iter().chain(pending.iter().cloned()).collect();
    if let Some(text) = all_of(st, &all, sc)? {
        props.push(prop_text(key, text));
    }
    Ok(())
}

/// Appends the `Sampling` property of a `TABLESAMPLE` scan.
pub(super) fn push_sampling_prop(
    st: &PlannerState<'_>,
    props: &mut Vec<Prop>,
    sample: Option<&pgarbor_sql::ir::TableSample>,
    sc_scan: Scope<'_>,
) -> Result<()> {
    if let Some(sample) = sample {
        let mut text = format!("{} ({})", sample.method.name(), render_one(st, &sample.percent, sc_scan)?);
        if let Some(seed) = &sample.repeatable {
            text.push_str(&format!(" REPEATABLE ({})", render_one(st, seed, sc_scan)?));
        }
        props.push(prop_text("Sampling", text));
    }
    Ok(())
}

/// The conjunction of `conds`, each with the query level of its terms.
pub(super) fn all_of(st: &PlannerState<'_>, conds: &[(BoundExpr, u32)], sc: Scope<'_>) -> Result<Option<String>> {
    let Some((_, level)) = conds.first() else { return Ok(None) };
    if conds.iter().all(|(_, l)| l == level) {
        let all = BoundExpr::and_all(conds.iter().map(|(e, _)| e.clone()).collect());
        return render_one(st, &all, Scope { level: *level, ..sc }).map(Some);
    }
    let mut texts = Vec::new();
    for (e, level) in conds {
        let parts = match &e.kind {
            ExprKind::Bool(b) if b.op == BoolOp::And => b.args.as_slice(),
            _ => std::slice::from_ref(e),
        };
        texts.extend(render_all(st, parts, Scope { level: *level, ..sc })?);
    }
    Ok(Some(format!("({})", texts.join(" AND "))))
}

/// True when `alias` is PG's generated name for a `VALUES` RTE, possibly suffixed by `set_rtable_names` (`*VALUES*_1`).
pub(super) fn is_values_name(name: &str) -> bool {
    name == "*VALUES*"
        || name
            .strip_prefix("*VALUES*_")
            .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

/// True when PostgreSQL's flat range table holds more than one entry: the members of an inheritance tree have one each.
pub(super) fn multi_relation(st: &PlannerState<'_>) -> bool {
    // PostgreSQL reads a VALUES list in FROM as a sub-query, so its range table has an entry for each of the two,
    // and every SELECT with no FROM or bare VALUES has an RTE_RESULT / RTE_VALUES entry (`explain.c`).
    let entries = st
        .range_names
        .iter()
        .map(|level| {
            if level.is_empty() {
                1
            } else {
                level.iter().map(|(alias, _)| 1 + usize::from(is_values_name(alias))).sum::<usize>()
            }
        })
        .sum::<usize>();
    // A table read through the sub-select that computes its virtual columns for grouping sets is one entry to PostgreSQL,
    // which puts no sub-select there (`expand_virtual_generated_columns`): the two entries have one name.
    let wrappers = st.computed.iter().filter(|((level, rt), computed)| {
        let names = st.range_names.get(*level as usize);
        let name = |rt: u32| names.and_then(|n| n.get((rt as usize).checked_sub(1)?)).map(|(alias, _)| alias);
        matches!(computed.members.as_slice(), [only] if name(*only).is_some() && name(*only) == name(*rt))
    });
    entries.saturating_sub(wrappers.count()) > 1
        || !st.inherit_scans.is_empty()
        || st.scratch.contains_key(INSERTS_ROWS)
        || st.scratch.contains_key(SET_OPERATION)
        || st.scratch.contains_key(WRITES_THROUGH_VIEW)
}

/// Set in `PlannerState::scratch` for a set operation: PostgreSQL's range table has an entry for each of its members,
/// also for one that reads no table.
pub(crate) const SET_OPERATION: &str = "explain.set_operation";

/// Set in `PlannerState::scratch` for a DML statement writing through a view: PostgreSQL keeps the view's RTE
/// beside the base table's RTE, so `rtable_size > 1` in EXPLAIN (VERBOSE).
pub(super) const WRITES_THROUGH_VIEW: &str = "explain.writes_through_view";

/// Set in `PlannerState::scratch` for an INSERT of a list of rows: PostgreSQL's range table has the list beside the
/// table written, and `range_names` has neither.
pub(super) const INSERTS_ROWS: &str = "explain.inserts_rows";

/// Set in `PlannerState::scratch` when the whole plan is a dummy `Result` replacing a single
/// eliminated subquery with no `FROM` clause (PG `ruleutils.c` uses unqualified name and `fN` fields).
pub(super) const DUMMY_SINGLE_REL: &str = "explain.dummy_single_rel";

/// Every expression a node owns (not its children's), used to find the sub-plans it references.
pub(super) fn owned_subplan_refs(node: &PlanNode) -> Vec<SubPlanRef> {
    let mut exprs: Vec<&BoundExpr> = Vec::new();
    match &node.kind {
        NodeKind::Gather(_) => {}
        NodeKind::Result(r) => {
            exprs.extend(r.exprs.iter());
            exprs.extend(r.one_time_filter.iter());
        }
        NodeKind::SeqScan(s) => {
            exprs.extend(s.sample.iter().flat_map(|s| s.exprs()));
            exprs.extend(s.tid.iter().flat_map(|t| &t.conds));
            exprs.extend(s.filter.iter());
        }
        NodeKind::IndexScan(s) => {
            exprs.extend(s.index_cond.iter());
            exprs.extend(s.method.iter().flat_map(|m| &m.order_by));
            exprs.extend(s.filter.iter());
        }
        NodeKind::BitmapHeapScan(s) => {
            exprs.extend(s.recheck.iter());
            exprs.extend(s.filter.iter());
        }
        NodeKind::BitmapIndexScan(s) => exprs.extend(s.index_cond.iter()),
        NodeKind::BitmapAnd(_) | NodeKind::BitmapOr(_) => {}
        NodeKind::ForeignScan(s) => exprs.extend(s.filter.iter()),
        NodeKind::VirtualScan(v) => {
            exprs.extend(v.sample.iter().flat_map(|s| s.exprs()));
            exprs.extend(v.eq_filters.iter().map(|(_, e)| e));
            exprs.extend(v.filter.iter());
        }
        NodeKind::ValuesScan(v) => {
            if !v.all_const {
                for row in &v.rows {
                    exprs.extend(row.iter());
                }
            }
            exprs.extend(v.filter.iter());
        }
        NodeKind::FunctionScan(f) => {
            exprs.extend(f.funcs.iter().map(|item| &item.expr));
            exprs.extend(f.filter.iter());
        }
        NodeKind::CteScan(c) => exprs.extend(c.filter.iter()),
        NodeKind::WorkTableScan(w) => exprs.extend(w.filter.iter()),
        NodeKind::TransitionScan(t) => exprs.extend(t.filter.iter()),
        NodeKind::Filter(f) => exprs.push(&f.predicate),
        NodeKind::BindCtes(b) => exprs.extend(b.binds.iter().flat_map(|b| &b.params)),
        NodeKind::Project(p) => exprs.extend(p.exprs.iter()),
        NodeKind::ProjectSet(p) => exprs.extend(p.exprs.iter()),
        NodeKind::NestedLoop(n) => {
            exprs.extend(n.qual.iter());
            exprs.extend(n.inner_params.iter());
        }
        NodeKind::HashJoin(h) => {
            exprs.extend(h.outer_keys.iter());
            exprs.extend(h.inner_keys.iter());
            exprs.extend(h.qual.iter());
        }
        NodeKind::MergeJoin(m) => {
            exprs.extend(m.left_keys.iter().map(|k| &k.expr));
            exprs.extend(m.right_keys.iter().map(|k| &k.expr));
            exprs.extend(m.qual.iter());
        }
        NodeKind::Aggregate(a) => {
            exprs.extend(a.group_keys.iter());
            exprs.extend(a.having.iter());
            for call in &a.aggs {
                exprs.extend(call.args.iter());
                exprs.extend(call.direct_args.iter());
                exprs.extend(call.filter.iter());
                exprs.extend(call.order_by.iter().map(|k| &k.expr));
            }
        }
        NodeKind::WindowAgg(w) => {
            exprs.extend(w.partition_by.iter());
            exprs.extend(w.order_by.iter().map(|k| &k.expr));
            for call in &w.funcs {
                exprs.extend(call.args.iter());
                exprs.extend(call.filter.iter());
            }
            exprs.extend(w.run_condition.iter());
            exprs.extend(w.filter.iter());
        }
        NodeKind::Sort(s) => exprs.extend(s.keys.iter().map(|k| &k.expr)),
        NodeKind::Limit(l) => {
            exprs.extend(l.count.iter());
            exprs.extend(l.offset.iter());
            exprs.extend(l.ties_keys.iter().map(|k| &k.expr));
        }
        NodeKind::ModifyTable(m) => {
            for (_, _, e) in &m.target.checks {
                exprs.push(e);
            }
            exprs.extend(m.target.wco.iter().map(|w| &w.expr));
            if let Some(ins) = &m.insert {
                for (_, e) in &ins.defaults {
                    exprs.push(e);
                }
                for (_, e) in &ins.generated {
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
            if let Some(upd) = &m.update {
                for (_, e) in &upd.assignments {
                    exprs.push(e);
                }
                for (_, e) in &upd.generated {
                    exprs.push(e);
                }
            }
            if let Some(mg) = &m.merge {
                exprs.extend(mg.on_condition.iter());
            }
            for action in m.merge.iter().flat_map(|mg| &mg.actions) {
                exprs.extend(action.condition.iter());
                match &action.kind {
                    MergePlanActionKind::Update(u) => exprs.extend(u.assignments.iter().chain(&u.generated).map(|(_, e)| e)),
                    MergePlanActionKind::Insert { values, spec } => {
                        exprs.extend(values);
                        exprs.extend(spec.defaults.iter().chain(&spec.generated).map(|(_, e)| e));
                    }
                    _ => {}
                }
            }
            exprs.extend(m.returning.iter());
        }
        NodeKind::Memoize(_)
        | NodeKind::Distinct(_)
        | NodeKind::SetOp(_)
        | NodeKind::Materialize(_)
        | NodeKind::LockRows(_) => {}
        NodeKind::Append(a) => exprs.extend(a.merge.iter().map(|k| &k.expr)),
    }
    let mut refs: Vec<SubPlanRef> = Vec::new();
    for e in exprs {
        e.walk(&mut |x: &BoundExpr| {
            if let ExprKind::SubPlan(sp) = &x.kind {
                refs.push((**sp).clone());
            }
            true
        });
    }
    refs
}

// ---------------------------------------------------------------------------------------------
// Annotation walk
// ---------------------------------------------------------------------------------------------

/// What a shown node inherits from the non-shown nodes above it: predicates of `Filter` nodes and the output expressions
/// of the nearest `Project`, both with the query level of their terms, and the scans of sub-selects, uppermost first.
#[derive(Default)]
pub(super) struct Pending {
    pub(super) filters: Vec<(BoundExpr, u32)>,
    pub(super) output: Option<(Vec<BoundExpr>, u32)>,
    pub(super) scans: Vec<HiddenScan>,
    /// The node is the target list of a sub-select that is part of the query around it. The nodes there compute it.
    pub(super) merged: bool,
    /// `output` is the target list of the input of an UPDATE or DELETE.
    pub(super) row_change: bool,
    /// For `ModifyOp::Merge`: `(join_output, join_cond_columns, partitioned)` propagated down to base scans.
    pub(super) merge_cols: Option<(Vec<BoundExpr>, Vec<BoundExpr>, bool)>,
    /// For `ModifyOp::Update`/`Delete` over joins: columns needed above this node, propagated down to base scans.
    /// Non-empty when under a DML join (`dml_join_output`): propagated needed columns and target rowid `rt_index`.
    pub(super) dml_cols: Option<(Vec<BoundExpr>, Option<u32>)>,
    /// Directly beneath a `GroupAggregate` with `GROUPING SETS`: PG wraps constant `Sort Key`s in parens.
    pub(super) wrap_const_sort: bool,
    /// Computed resjunk sort expressions pushed down from a `Merge Append` to its children for `Output:`.
    pub(super) merge_sort_exprs: Vec<BoundExpr>,
    /// Computed `ORDER BY` expressions pushed from `Sort` onto an inheritance `Result` (`inherit.out:1667`).
    pub(super) sort_result_exprs: Vec<BoundExpr>,
    /// Columns to emit in `Output:` order under a `ProjectSet -> Gather Merge -> Result -> Sort` (`select_parallel:1254`).
    pub(super) gather_sort_order: Vec<BoundExpr>,
    /// Outer child of a `NestedLoop`: PG uses `use_physical_tlist` for an unfiltered `SeqScan`.
    pub(super) is_nl_outer: bool,
    /// Columns referenced as `SubPlan::args` by a different `SubPlan` at an ancestor `Aggregate`
    /// (e.g. `groupingsets:599,632`), so a `SeqScan` owning its own `SubPlan` does not emit
    /// unused argument columns (`join:7106..7218`).
    pub(super) ancestor_subplan_cols: Vec<BoundExpr>,
    /// Whole-row `NestLoopParam` columns passed from a `NestedLoop`'s outer `SeqScan` to its inner
    /// side (e.g. `join:10153`: `Output: i.f1, i.*`).
    pub(super) nl_outer_whole_rows: Vec<BoundExpr>,
    /// Inside the inner subtree of a `NestedLoop`: distinguishes `NestLoopParam` `OuterRef`s from
    /// correlated subquery `OuterRef`s (`join:2389` vs `partition_join:777`).
    pub(super) in_nestloop_inner: bool,
    /// True when this node sits below a shown parent node at the same query level.
    pub(super) has_parent: bool,
}

/// A sub-select's scan that is not shown: its columns `vars` have the values `exprs`, terms of the level `within`.
pub(super) struct HiddenScan {
    pub(super) level: u32,
    pub(super) rt_index: u32,
    pub(super) merged: bool,
    pub(super) vars: Vec<BoundExpr>,
    pub(super) exprs: Vec<BoundExpr>,
    pub(super) within: u32,
}
