//! Filter pushdown/planning, null-test elimination, row locking, and scan-node helpers.
use std::rc::Rc;

use pgarbor_catalog::{CatalogSnapshot, ConstraintKind, Relation};
use pgarbor_common::{PgError, Result};
use pgarbor_sql::ir::{BoolOp, BoundExpr, ExprKind};
use pgarbor_types::oids;

use crate::context::{ConstraintExclusion, PlannerState};
use crate::logical::{LockedTable, LogicalFilter, LogicalNode, LogicalPlan, LogicalScan, Policy, ScanSource};
use crate::paths::{Path, Rel};
use crate::plan::{
    CteBodyPlan, FilterNode, JoinType, LockRowsNode, LockTarget, NodeKind, PlanNode, ResultNode,
    SortKeySpec, TableRef, UnscannedRelation,
};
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

/// PostgreSQL's dummy relation: a `Result` with `One-Time Filter: false` that keeps the replaced
/// node's output layout, so the nodes above resolve their columns as before.
pub(crate) fn dummy_result(st: &mut PlannerState, node: PlanNode) -> PlanNode {
    crate::unscanned::require_scans(st, &node);
    let exprs: Vec<BoundExpr> = node.out.iter().map(|c| BoundExpr::null(c.ty)).collect();
    let mut unscanned = Vec::new();
    unscanned_relations(&node, &mut unscanned);
    let kind = NodeKind::Result(ResultNode { exprs, one_time_filter: Some(BoundExpr::bool_const(false)), unscanned });
    let level = node.vars_level();
    let mut dummy = st.new_node(kind, node.out);
    dummy.level = level;
    dummy.vars = node.vars;
    dummy.est.rows = 0.0;
    dummy.est.width = node.est.width;
    dummy
}

/// The relations the scans under `node` would have opened.
pub(crate) fn unscanned_relations(node: &PlanNode, out: &mut Vec<UnscannedRelation>) {
    let scan = |table: &TableRef, is_virtual| UnscannedRelation { table: table.clone(), is_virtual };
    match &node.kind {
        NodeKind::SeqScan(n) => out.push(scan(&n.table, false)),
        NodeKind::IndexScan(n) => out.push(scan(&n.table, false)),
        NodeKind::BitmapHeapScan(n) => out.push(scan(&n.table, false)),
        NodeKind::VirtualScan(n) => out.push(scan(&n.table, true)),
        NodeKind::ForeignScan(n) => out.push(scan(&n.table, false)),
        NodeKind::Result(n) => out.extend(n.unscanned.iter().cloned()),
        _ => {}
    }
    node.children().into_iter().for_each(|child| unscanned_relations(child, out));
}

/// `FOR UPDATE` / `FOR SHARE`: the input is passed through; each locked table's rowid slot is located
/// in the input layout.
pub(crate) fn lock_rows_node(st: &mut PlannerState, tables: &[LockedTable], child: PlanNode) -> Result<PlanNode> {
    let mut targets = Vec::with_capacity(tables.len());
    for LockedTable { table, rt_index, strength, wait, check_as } in tables {
        // A foreign row has no identity, and its wrapper takes no lock (PG `ROW_MARK_COPY`).
        if st.ctx.env.snapshot().relation(*table).is_some_and(|r| r.kind == pgarbor_catalog::RelKind::ForeignTable) {
            continue;
        }
        // A row of `pg_class` is known by its `oid`, its first column.
        let found = if *table == crate::build::PG_CLASS {
            let oid = |v: &BoundExpr| matches!(&v.kind, ExprKind::Column(c) if c.rt_index == *rt_index && c.attnum == 1);
            child.vars.iter().position(oid).map(|slot| slot as u32)
        } else {
            find_rowid_slot(&child, *rt_index)
        };
        match found {
            Some(rowid_slot) => {
                let system = crate::build_dml::target_system(&child.vars, 0, *rt_index);
                let inherited = st.is_inherit_scan(st.cur_level, *rt_index);
                let start = match *table {
                    crate::build::PG_CLASS => rowid_slot,
                    _ => first_column_slot(st, &child, *table, rowid_slot)?,
                };
                targets.push(LockTarget {
                    table_oid: *table,
                    rowid_slot,
                    start,
                    system,
                    inherited,
                    strength: *strength,
                    wait: *wait,
                    check_as: *check_as,
                });
            }
            None => {
                return Err(PgError::internal(format!(
                    "row identity of range entry {rt_index} is not available for row locking"
                )))
            }
        }
    }
    let est = child.est;
    let vars = child.vars.clone();
    let ordering = child.ordering.clone();
    let out = child.out.clone();
    let kind = NodeKind::LockRows(Box::new(LockRowsNode {
        input: child,
        targets,
    }));
    let mut node = st.new_node(kind, out);
    node.vars = vars;
    node.ordering = ordering;
    node.est = est;
    Ok(node)
}

/// The slot of a locked table's first column: its columns, then perhaps system columns, come before the row identity.
fn first_column_slot(st: &PlannerState, node: &PlanNode, table: pgarbor_common::Oid, rowid_slot: u32) -> Result<u32> {
    let columns = st.ctx.env.snapshot().relation(table).map(|r| r.columns.len());
    let before = node.vars.get(..rowid_slot as usize).unwrap_or_default();
    let system = |v: &&BoundExpr| matches!(&v.kind, ExprKind::Column(c) if (-6..0).contains(&c.attnum));
    columns
        .and_then(|n| before.len().checked_sub(n + before.iter().rev().take_while(system).count()))
        .and_then(|slot| u32::try_from(slot).ok())
        .ok_or_else(|| PgError::internal(format!("columns of table {table} are not available for row locking")))
}

// ---------------------------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------------------------

/// Output width estimate of a node with `lp`'s slots using catalog lengths where available.
pub(super) fn width_of(lp: &LogicalPlan) -> u32 {
    cost::output_width(&lp.out)
}

/// Estimated rows of a leaf scan after its (processed) quals.
pub(super) fn scan_rows(st: &PlannerState, scan: &LogicalScan, quals: &[BoundExpr]) -> Result<f64> {
    let tuples = cost::table_rows(st, scan)?;
    let mut rows = tuples;
    for q in quals {
        rows *= match uncounted_equality(st, scan, q, tuples) {
            Some(share) => share,
            None => cost::selectivity(q)?,
        };
    }
    Ok(rows.round().max(1.0))
}

/// The share of `column = value` or `column <> value` over a column nothing counted: PostgreSQL's
/// `get_variable_numdistinct` takes each row of a relation with fewer than `DEFAULT_NUM_DISTINCT` (200) rows,
/// and each row of a VALUES list, to hold its own value. `None` leaves the defaults.
fn uncounted_equality(st: &PlannerState, scan: &LogicalScan, q: &BoundExpr, tuples: f64) -> Option<f64> {
    let ExprKind::Op(o) = &q.kind else { return None };
    let [a, b] = o.args.as_slice() else { return None };
    let column = |e: &BoundExpr| matches!(&e.kind, ExprKind::Column(c) if c.levels_up == 0 && c.rt_index == scan.rt_index && e.ty.oid != oids::BOOL);
    let applies = match &scan.source {
        ScanSource::Values { .. } => true,
        // PostgreSQL follows a CTE's column into its query, to the statistics of a table if it comes from one
        // (`examine_simple_variable`): only a VALUES list is known to have none.
        ScanSource::Cte { cte_id } => tuples < 200.0 && st.ctes.get(*cte_id as usize).is_some_and(|c| {
            matches!(&c.body, CteBodyPlan::Query(p) if matches!(p.kind, NodeKind::ValuesScan(_)))
        }),
        ScanSource::Function { .. } => tuples < 200.0,
        _ => false,
    };
    let other = match (column(a), column(b)) {
        (true, false) => b,
        (false, true) => a,
        _ => return None,
    };
    if !applies || !matches!(other.kind, ExprKind::Const(_) | ExprKind::Param(_)) {
        return None;
    }
    let one = 1.0 / tuples.max(1.0);
    match o.op.name.as_str() {
        "=" => Some(one),
        "<>" => Some(1.0 - one),
        _ => None,
    }
}

/// A leaf scan node that reads its own rows (layout and bind-time vars from `lp`), with the quals
/// already stored in `kind`.
/// The name of range table entry `rt_index` of the query level being planned.
pub(super) fn range_alias(st: &PlannerState, rt_index: u32) -> String {
    let names = st.range_names.get(st.cur_level as usize);
    let entry = names.and_then(|names| names.get((rt_index as usize).checked_sub(1)?));
    entry.map(|(alias, _)| alias.clone()).unwrap_or_default()
}

pub(super) fn scan_node(st: &PlannerState, lp: &LogicalPlan, kind: NodeKind, shape: &str, rows: f64) -> Result<PlanNode> {
    let est = cost::cost_node(shape, rows, width_of(lp), &[])?;
    let mut node = st.new_node(kind, lp.out.clone());
    node.vars = lp.vars.clone();
    node.est = est;
    Ok(node)
}

/// A scan of rows that no table holds (PostgreSQL `cost_functionscan`, `cost_valuesscan`, `cost_ctescan`):
/// `once` is paid before the first row, `fetch` and the conditions for each row read.
pub(super) fn rows_node(st: &PlannerState, scan: &LogicalScan, lp: &LogicalPlan, kind: NodeKind, rows: f64, fetch: f64, once: f64) -> Result<PlanNode> {
    let mut node = scan_node(st, lp, kind, "result", rows)?;
    let test = scan.quals.iter().map(|q| qual_order::per_row(st.ctx.env, &st.subplans, q)).sum::<f64>();
    let tuples = cost::table_rows(st, scan)?;
    node.est.startup_cost = once;
    // Summed in PostgreSQL's order, so that a cost that ends in a half prints alike.
    let each = if fetch > cost::cpu_tuple_cost() * 1.5 { cost::cpu_tuple_cost() + (cost::cpu_tuple_cost() + test * cost::cpu_operator_cost()) } else { fetch + test * cost::cpu_operator_cost() };
    node.est.total_cost = once + tuples * each;
    Ok(node)
}

/// Fill the layout of a node built by another module when it left it empty.
pub(super) fn fill_layout(node: &mut PlanNode, lp: &LogicalPlan) {
    if node.vars.is_empty() {
        node.vars = lp.vars.clone();
    }
    if node.out.is_empty() {
        node.out = lp.out.clone();
    }
}

/// Keys of `keys` (over the input's terms) that are some `exprs[i]`, rewritten to `outs[i]`. The result
/// is the longest prefix whose keys all survive the projection.
pub(super) fn map_ordering(keys: &[SortKeySpec], exprs: &[BoundExpr], outs: &[BoundExpr]) -> Vec<SortKeySpec> {
    let mut result = Vec::new();
    for key in keys {
        let mapped = exprs.iter().position(|e| key.orders(e)).and_then(|i| outs.get(i));
        match mapped {
            Some(out) => {
                let mut k = key.clone();
                k.expr = out.clone();
                result.push(k);
            }
            None => break,
        }
    }
    result
}

/// The rowid slot of range entry `rt` in the output row of `node`, if `node` exposes it.
/// Scans with rowids put it after the table's columns; joins concatenate outer ++ inner (only the outer side survives
/// Semi/Anti joins); row-preserving nodes pass it through.
fn find_rowid_slot(node: &PlanNode, rt: u32) -> Option<u32> {
    let rowid_scan = match &node.kind {
        NodeKind::SeqScan(s) => s.with_rowid.then_some(s.system.len()),
        NodeKind::ForeignScan(s) => s.with_rowid.then_some(s.system.len()),
        NodeKind::IndexScan(s) => s.with_rowid.then_some(s.system.len()),
        NodeKind::BitmapHeapScan(s) => s.with_rowid.then_some(s.system.len()),
        _ => None,
    };
    if let Some(after) = rowid_scan {
        let of_rt = matches!(node.vars.first().map(|v| &v.kind), Some(ExprKind::Column(c)) if c.levels_up == 0 && c.rt_index == rt);
        if !of_rt {
            return None;
        }
        return node.width().checked_sub(1 + after).map(|w| w as u32);
    }
    match &node.kind {
        NodeKind::Filter(_)
        | NodeKind::Sort(_)
        | NodeKind::Limit(_)
        | NodeKind::Distinct(_)
        | NodeKind::LockRows(_)
        | NodeKind::BindCtes(_)
        | NodeKind::Memoize(_)
        | NodeKind::Materialize(_) => node.children().first().and_then(|c| find_rowid_slot(c, rt)),
        NodeKind::NestedLoop(_) | NodeKind::HashJoin(_) | NodeKind::MergeJoin(_) => {
            let join_type = match &node.kind {
                NodeKind::NestedLoop(j) => j.join_type,
                NodeKind::HashJoin(j) => j.join_type,
                NodeKind::MergeJoin(j) => j.join_type,
                _ => return None,
            };
            let children = node.children();
            if children.len() != 2 {
                return None;
            }
            let outer = children[0];
            if let Some(slot) = find_rowid_slot(outer, rt) {
                return Some(slot);
            }
            if matches!(join_type, JoinType::Semi | JoinType::Anti) {
                return None;
            }
            find_rowid_slot(children[1], rt).map(|slot| slot + outer.width() as u32)
        }
        // The `Project` that puts the sides of a swapped join back in order, and the members of an inheritance tree
        // (`Result` if there is none), whose rows are all in the layout of their parent.
        NodeKind::Project(_) | NodeKind::Append(_) | NodeKind::Result(_) => node
            .vars
            .iter()
            .position(|v| matches!(&v.kind, ExprKind::Column(c) if c.levels_up == 0 && c.rt_index == rt && c.attnum == super::ROWID_ATTNUM))
            .and_then(|slot| u32::try_from(slot).ok()),
        _ => None,
    }
}

/// `call`, a function in FROM, with its arguments folded as PG's `eval_const_expressions` folds them. The call itself
/// is left alone: it returns the rows.
pub(super) fn simplify_arguments(st: &mut PlannerState, mut call: BoundExpr) -> Result<BoundExpr> {
    let arguments: Vec<&mut BoundExpr> = match &mut call.kind {
        ExprKind::FuncCall(f) => f.args.iter_mut().collect(),
        ExprKind::JsonTable(t) => std::iter::once(&mut t.context).chain(t.passing.iter_mut().map(|(_, value)| value)).collect(),
        _ => Vec::new(),
    };
    for argument in arguments {
        *argument = crate::simplify::simplify_expr(st, argument.clone())?;
    }
    Ok(call)
}
