//! Filter pushdown/planning, null-test elimination, row locking, and scan-node helpers.
use std::rc::Rc;

use pgarbor_catalog::{CatalogSnapshot, ConstraintKind, Relation};
use pgarbor_common::{PgError, Result};
use pgarbor_sql::ir::{BoolOp, BoundExpr, ExprKind};

use crate::context::{ConstraintExclusion, PlannerState};
use crate::logical::{LogicalFilter, LogicalNode, LogicalPlan, LogicalScan, Policy, ScanSource};
use crate::paths::{Path, Rel};
use crate::plan::{FilterNode, JoinType, NodeKind, PlanNode};
use crate::scan_cost::Cost;
use crate::{cost, qual_order, simplify, subplan};

/// Check `quals`, which [`goes_into`] allows, in the part `plan` of a sub-select.
pub(super) fn put_into(st: &mut PlannerState, plan: &mut LogicalPlan, quals: &[BoundExpr]) -> Result<()> {
    pgarbor_common::stack::check()?;
    match &mut plan.node {
        LogicalNode::Sort(sort) => put_into(st, &mut sort.input, quals),
        LogicalNode::Distinct(distinct) => put_into(st, &mut distinct.input, quals),
        LogicalNode::SetOp(s) => {
            put_into(st, &mut s.left, quals)?;
            put_into(st, &mut s.right, quals)
        }
        LogicalNode::Project(project) => {
            let mut values = Vec::with_capacity(quals.len());
            for q in quals {
                let value = q.clone().transform(&mut |e: BoundExpr| {
                    Ok(match &e.kind {
                        ExprKind::Column(c) if c.levels_up == 0 => {
                            usize::try_from(c.attnum - 1).ok().and_then(|i| project.exprs.get(i)).cloned().unwrap_or(e)
                        }
                        _ => e,
                    })
                })?;
                let value = simplify::simplify_expr(st, value)?;
                if !matches!(value.kind, ExprKind::Const(pgarbor_types::Datum::Bool(true))) {
                    values.push(value);
                }
            }
            if values.is_empty() { Ok(()) } else { restrict(st, &mut project.input, values) }
        }
        _ => Err(PgError::internal("a condition cannot go into this part of a sub-select")),
    }
}

/// Put the conditions below the projection and the windows of `plan`, into `HAVING` where it groups.
pub(super) fn restrict(st: &mut PlannerState, plan: &mut LogicalPlan, quals: Vec<BoundExpr>) -> Result<()> {
    pgarbor_common::stack::check()?;
    match &mut plan.node {
        LogicalNode::Sort(sort) => restrict(st, &mut sort.input, quals),
        LogicalNode::Distinct(distinct) => restrict(st, &mut distinct.input, quals),
        LogicalNode::Project(project) => restrict(st, &mut project.input, quals),
        LogicalNode::Window(window) => restrict(st, &mut window.input, quals),
        LogicalNode::Aggregate(aggregate) => {
            let mut down = Vec::new();
            let mut having = Vec::new();
            for q in quals {
                // A condition on whole grouping expressions holds for every row of its group.
                let rest = q.clone().transform(&mut |e: BoundExpr| {
                    Ok(if aggregate.group_exprs.contains(&e) { BoundExpr::null(e.ty) } else { e })
                })?;
                // GROUPING() is evaluated by the aggregate too: its arguments are indexes, so it is not a column.
                let keys_only = !aggregate.group_exprs.is_empty()
                    && !rest.any(&mut |e| matches!(e.kind, ExprKind::Column(_) | ExprKind::Aggref(_) | ExprKind::Grouping(_)))
                    // PG `subquery_planner` leaves a volatile condition in `HAVING`.
                    && !crate::cte::expr_volatile(&q)
                    && !tells_groups_apart(st, &q, &aggregate.group_exprs)?;
                if keys_only { down.push(q) } else { having.push(q) }
            }
            aggregate.having.extend(having);
            if down.is_empty() {
                return Ok(());
            }
            let input = aggregate.input.clone();
            aggregate.input = crate::pushdown::push_down_quals(st, input, down)?;
            Ok(())
        }
        _ => {
            *plan = crate::pushdown::push_down_quals(st, plan.clone(), quals)?;
            Ok(())
        }
    }
}

/// Whether `q` could differ between values that grouping by `keys` takes as one.
fn tells_groups_apart(st: &PlannerState, q: &BoundExpr, keys: &[BoundExpr]) -> Result<bool> {
    // No column of a query is in this range table entry, which stands for the keys here.
    const KEYS: u32 = u32::MAX;
    let named = q.clone().transform(&mut |e: BoundExpr| {
        Ok(match keys.iter().position(|k| *k == e) {
            Some(i) => {
                let mut column = BoundExpr::column(0, KEYS, i16::try_from(i + 1).unwrap_or(i16::MAX), e.ty);
                column.collation = e.collation;
                column
            }
            None => e,
        })
    })?;
    Ok(crate::same_value::tells_apart(st, &named, &|c| c.levels_up == 0 && c.rt_index == KEYS))
}

/// Each path of the input with the conditions of `f` on its rows.
pub(crate) fn filter_paths(st: &mut PlannerState, f: &LogicalFilter, input: Rel) -> Result<Rel> {
    // The conditions belong to the block of their input, which is not the current one here.
    let level = f.input.level;
    let is_gate = |q: &BoundExpr| {
        let lateral = st.setop_inputs.get(&level) == Some(&true)
            && q.any(&mut |e: &BoundExpr| matches!(&e.kind, ExprKind::Column(c) if c.levels_up > 0));
        !lateral && crate::gating::is_gate(q)
    };
    let per_row = f.quals.iter().filter(|q| !is_gate(q)).map(|q| qual_order::per_row(st.ctx.env, &st.subplans, q)).sum::<f64>() * cost::cpu_operator_cost();
    let mut share = 1.0;
    for q in &f.quals {
        if !is_gate(q) {
            share *= cost::selectivity(q)?;
        }
    }
    let shown: Rc<Vec<BoundExpr>> = Rc::new(f.quals.clone());
    input.map(|path| {
        let cost = Cost { total: path.cost.total + per_row * path.rows, ..path.cost };
        let quals = Rc::clone(&shown);
        let made = path.above(st, cost, move |st, child| filter_node(st, child, &quals, level));
        Ok(Path { rows: path.rows * share, ..made })
    })
}

pub(super) fn plan_filter(st: &mut PlannerState, f: &LogicalFilter) -> Result<PlanNode> {
    let const_false = is_const_false(&f.quals);
    let saved = const_false.then_some((st.subplans.len(), st.next_plan_num, st.initplan_cost, st.converted.len()));
    let child = super::plan_logical(st, &f.input)?;
    let node = filter_node(st, child, &f.quals, f.input.level)?;
    if let Some((len, plan_num, init_cost, converted_len)) = saved
        && matches!(&node.kind, NodeKind::Result(r) if r.one_time_filter.as_ref().is_some_and(BoundExpr::is_false_const))
    {
        // PG never plans subplans inside a relation gated away by constant WHERE false (`join:9386`).
        st.subplans.truncate(len);
        st.next_plan_num = plan_num;
        st.initplan_cost = init_cost;
        st.converted.truncate(converted_len);
    }
    Ok(node)
}

pub(super) fn filter_node(st: &mut PlannerState, child: PlanNode, f_quals: &[BoundExpr], level: u32) -> Result<PlanNode> {
    let mut quals = Vec::with_capacity(f_quals.len());
    for q in f_quals {
        quals.push(subplan::process_sublinks_over(st, &child.vars, q.clone())?);
    }
    let predicate = match qual_order::filter(st, quals) {
        Some(p) => p,
        None => return Ok(child),
    };
    let mut inner = &child;
    while let NodeKind::Project(p) = &inner.kind {
        if p.shown.is_some() || p.scan.as_ref().is_some_and(|s| !s.merged) {
            break;
        }
        inner = &p.input;
    }
    let is_relation = matches!(
        inner.kind,
        NodeKind::SeqScan(_)
            | NodeKind::NestedLoop(_)
            | NodeKind::HashJoin(_)
            | NodeKind::MergeJoin(_)
            | NodeKind::Append(_)
            | NodeKind::CteScan(_)
    ) || matches!(
        &inner.kind,
        NodeKind::Project(p) if p.scan.is_some()
    );
    if is_relation && is_const_false(std::slice::from_ref(&predicate)) {
        return Ok(dummy_result(st, child));
    }
    // A condition pushed into a member of an appendrel reads the lateral row as any other of its conditions does.
    let lateral = st.setop_inputs.get(&level) == Some(&true)
        && predicate.any(&mut |e: &BoundExpr| matches!(&e.kind, ExprKind::Column(c) if c.levels_up > 0));
    let gate = !lateral && crate::gating::is_gate(&predicate);
    // PG `create_gating_plan` / `clausesel.c`: a pseudoconstant condition passes all rows or none,
    // so it keeps the input's row estimate and costs no more than the plan below it.
    let est = match gate {
        true => child.est,
        false => cost::cost_node("filter", child.est.rows * cost::selectivity(&predicate)?, child.est.width, &[child.est])?,
    };
    // PG `create_gating_plan` puts no `Result` above a trivial one: the gate becomes its own.
    let mut child = child;
    // A plan that has no rows stays as it is: PG asks its dummy relation nothing else.
    if let NodeKind::Result(r) = &child.kind
        && r.one_time_filter.as_ref().is_some_and(BoundExpr::is_false_const) && is_const_false(std::slice::from_ref(&predicate)) {
            return Ok(child);
        }
    if let NodeKind::Result(r) = &mut child.kind
        && gate
    {
        match r.one_time_filter.take() {
            None => r.one_time_filter = Some(predicate),
            Some(existing) if existing.is_false_const() => {
                r.one_time_filter = Some(existing);
                return Ok(child);
            }
            Some(existing) => {
                let mut conjuncts = Vec::new();
                for part in [predicate, existing] {
                    match part.kind {
                        ExprKind::Bool(b) if b.op == BoolOp::And => conjuncts.extend(b.args),
                        _ => conjuncts.push(part),
                    }
                }
                r.one_time_filter = Some(BoundExpr::and_all(conjuncts));
            }
        }
        child.est = est;
        return Ok(child);
    }
    if let NodeKind::Filter(f) = &mut child.kind
        && gate
        && f.gate
    {
        let existing = std::mem::replace(&mut f.predicate, BoundExpr::bool_const(true));
        let mut conjuncts = Vec::new();
        for part in [predicate, existing] {
            match part.kind {
                ExprKind::Bool(b) if b.op == BoolOp::And => conjuncts.extend(b.args),
                _ => conjuncts.push(part),
            }
        }
        f.predicate = BoundExpr::and_all(conjuncts);
        child.est = est;
        return Ok(child);
    }
    let vars = child.vars.clone();
    let ordering = child.ordering.clone();
    let out = child.out.clone();
    let mut node = st.new_node(NodeKind::Filter(Box::new(FilterNode { input: child, predicate, gate })), out);
    node.vars = vars;
    node.ordering = ordering;
    node.est = est;
    Ok(node)
}

/// The collapsed form `simplify_quals` gives a qual list that can never be TRUE.
/// The row security conditions of a table scan, and all its conditions with these first, ready to be evaluated.
pub(crate) fn scan_conditions(st: &mut PlannerState, level: u32, scan: &LogicalScan) -> Result<(Vec<Policy>, Vec<BoundExpr>)> {
    let mut quals = scan.quals.clone();
    // `level` is the query level of the scan.
    if judged_by_own_columns(st, level, scan) {
        drop_null_tests(st, scan, &mut quals);
    }
    let mut policies = scan.policies.clone();
    for p in &mut policies {
        p.qual = subplan::process_sublinks(st, p.qual.clone())?;
    }
    if let ScanSource::Table { table, .. } = &scan.source
        && let Some(rel) = st.ctx.env.snapshot().relation(table.oid) {
            quals = quals.into_iter().map(|q| qual_order::without_own_collations(rel, scan.rt_index, q)).collect::<Result<_>>()?;
        }
    let quals = subplan::process_sublinks_in(st, quals)?;
    let mut quals = qual_order::equalities_last(st.ctx.env, !policies.is_empty(), quals);
    for p in &mut policies {
        if p.merged
            && let Some(pos) = quals.iter().position(|q| *q == p.qual) {
                quals.remove(pos);
            }
        p.merged = true;
    }
    let mut all: Vec<BoundExpr> = policies.iter().map(|p| p.qual.clone()).collect();
    all.extend(quals);
    if let Some(never) = all.iter().find(|q| is_const_false(std::slice::from_ref(q))) {
        return Ok((Vec::new(), vec![never.clone()]));
    }
    // `constraint_exclusion = on` looks at every table, not only at the members of an inheritance tree.
    if let ScanSource::Table { table, .. } = &scan.source {
        let entry = (st.current_level(), scan.rt_index);
        if st.ctx.options.constraint_exclusion == ConstraintExclusion::On && !st.is_inherit_scan(entry.0, entry.1) && !st.append_rels.contains_key(&entry) {
            let env = st.ctx.env;
            if let Some(rel) = env.snapshot().relation(table.oid)
                && crate::inherit::excluded(st, rel, scan.rt_index, &all, true)? {
                    return Ok((Vec::new(), vec![BoundExpr::bool_const(false)]));
                }
        }
    }
    Ok((policies, all))
}

/// Decide the tests for NULL among the conditions of a table scan that ask about a column that cannot be NULL
/// (PG `restriction_is_always_true`, `restriction_is_always_false`).
pub(crate) fn drop_null_tests(st: &PlannerState, scan: &LogicalScan, quals: &mut Vec<BoundExpr>) {
    let ScanSource::Table { table, is_virtual: false } = &scan.source else { return };
    decide_null_tests(st, &[(scan.rt_index, table.oid)], quals);
}

/// Whether the NOT NULL columns of the scanned table hold for every row of the scan. The members of an inheritance
/// tree may disagree with their parent, so theirs are judged one by one. Those of a partitioned table go by the
/// parent's constraints (PG `var_is_nonnullable`), which vouch for the partitions even where one has its own NOT VALID.
fn judged_by_own_columns(st: &PlannerState, level: u32, scan: &LogicalScan) -> bool {
    let partitioned = match &scan.source {
        ScanSource::Table { table, .. } => st.ctx.env.snapshot().is_partitioned(table.oid),
        _ => false,
    };
    partitioned || !st.is_inherit_scan(level, scan.rt_index)
}

/// The same for the conditions of a join. A column that a join below may null-extend can be NULL here, and a table
/// that stands for its inheritance tree is judged by its members alone.
pub(crate) fn drop_join_null_tests(st: &PlannerState, left: &LogicalPlan, right: &LogicalPlan, quals: &mut Vec<BoundExpr>) {
    let mut tables = Vec::new();
    collect_never_nulled(st, left, &mut tables);
    collect_never_nulled(st, right, &mut tables);
    decide_null_tests(st, &tables, quals);
}

fn collect_never_nulled(st: &PlannerState, plan: &LogicalPlan, out: &mut Vec<(u32, pgarbor_common::Oid)>) {
    match &plan.node {
        LogicalNode::Scan(scan) => {
            if let ScanSource::Table { table, is_virtual: false } = &scan.source
                && judged_by_own_columns(st, plan.level, scan) {
                    out.push((scan.rt_index, table.oid));
                }
        }
        LogicalNode::Join(j) => {
            if matches!(j.join_type, JoinType::Inner | JoinType::Left | JoinType::Semi | JoinType::Anti) {
                collect_never_nulled(st, &j.left, out);
            }
            if matches!(j.join_type, JoinType::Inner | JoinType::Right) {
                collect_never_nulled(st, &j.right, out);
            }
        }
        LogicalNode::Filter(f) => collect_never_nulled(st, &f.input, out),
        _ => {}
    }
}

/// The columns of `rel` that no row has NULL in. A NOT NULL constraint that is NOT VALID says nothing about the rows that
/// were there before it (PG `ATTNULLABLE_VALID`).
pub(crate) fn not_null_columns<'a>(snap: &'a CatalogSnapshot, rel: &'a Relation) -> impl Iterator<Item = i16> + 'a {
    let unproven: Vec<i16> = snap
        .constraints_of(rel.oid)
        .into_iter()
        .filter(|c| c.kind == ConstraintKind::NotNull && !c.validated)
        .flat_map(|c| c.columns.iter().copied())
        .collect();
    rel.columns.iter().filter(move |c| c.not_null && !unproven.contains(&c.attnum)).map(|c| c.attnum)
}

pub(crate) fn decide_null_tests(st: &PlannerState, tables: &[(u32, pgarbor_common::Oid)], quals: &mut Vec<BoundExpr>) {
    let never_null = |e: &BoundExpr| match &e.kind {
        ExprKind::Column(c) if c.levels_up == 0 => tables.iter().any(|&(rt, oid)| {
            let snap = st.ctx.env.snapshot();
            c.rt_index == rt
                && snap.relation(oid).is_some_and(|rel| {
                    c.attnum < 0 || not_null_columns(snap, rel).any(|attnum| attnum == c.attnum)
                })
        }),
        _ => false,
    };
    // What the condition is in every row, if that is known.
    let decided = |q: &BoundExpr| match &q.kind {
        ExprKind::NullTest(t) if !t.row_semantics && never_null(&t.arg) => Some(!t.is_null),
        _ => None,
    };
    let any = |q: &BoundExpr, value: bool| match &q.kind {
        ExprKind::Bool(b) if b.op == BoolOp::Or && value => b.args.iter().any(|a| decided(a) == Some(true)),
        ExprKind::Bool(b) if b.op == BoolOp::Or => b.args.iter().all(|a| decided(a) == Some(false)),
        _ => decided(q) == Some(value),
    };
    if quals.iter().any(|q| any(q, false)) {
        *quals = vec![BoundExpr::bool_const(false)];
    } else {
        quals.retain(|q| !any(q, true));
    }
}

pub(crate) fn is_const_false(quals: &[BoundExpr]) -> bool {
    matches!(quals, [q] if q.is_false_const() || q.is_null_const())
}

#[path = "planner_filter_helpers.rs"]
mod helpers;

pub(crate) use helpers::{dummy_result, lock_rows_node, unscanned_relations};
pub(super) use helpers::{
    fill_layout, map_ordering, range_alias, rows_node, scan_node, scan_rows, simplify_arguments,
    width_of,
};
