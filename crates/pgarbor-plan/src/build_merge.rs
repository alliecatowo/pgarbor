//! MERGE planning (amendment pgarbor-plan-merge-wco). PG references: `prep/prepjointree.c`
//! (`transform_MERGE_to_join`), `plan/createplan.c` (`create_modifytable_plan`), `nodeModifyTable.c`
//! (`ExecMerge*`).
//!
//! The input of the `ModifyTable` is the join of the target scan (with its rowid) and the source:
//! INNER when only `WHEN MATCHED` clauses exist, source LEFT JOIN target with `NOT MATCHED [BY TARGET]`,
//! target LEFT JOIN source with `NOT MATCHED BY SOURCE`, FULL with both. The source is wrapped in a
//! projection that adds a constant TRUE marker column, so a NULL marker means "no source row" and a NULL
//! rowid means "no target row". Every action expression is rewritten to `InputRef`s over the physical
//! join output (slots found structurally in the planned node's `vars`).
use pgarbor_common::{PgError, Result};
use pgarbor_sql::ir::{
    Assignment, BoolExpr, BoolOp, BoundExpr, BoundMerge, ColumnRef, ExprKind, MergeActionKind, MergeMatchKind, Overriding,
};
use pgarbor_catalog::model::GeneratedKind;
use pgarbor_types::TypeId;

use crate::build;
use crate::build_dml::{
    is_triggered_view,
    assign_fields, check_update_targets, column_of, plan_row_source, row_source, default_expr, generated_exprs, in_level, lower_assignment, lower_returning, WholeRows, TABLEOID_ATTNUM,
    lower_value, remap_columns, returning_system, table_ref, target_alias, target_checks, with_ctes,
};
use crate::context::PlannerState;
use crate::logical::{LogicalJoin, LogicalNode, LogicalPlan, LogicalProject, ScanSource};
use crate::plan::{
    InsertSpec, JoinType, MergePlanAction, MergePlanActionKind, MergeSpec, ModifyOp, ModifyTableNode, ModifyTarget,
    NodeKind, OutCol, PlanNode, ProjectNode, UpdateSpec,
};
use crate::{planner, pushdown, simplify, subplan};

/// The `(a, b) = (SELECT ..)` items that the statement's parameters stand for. PostgreSQL numbers these
/// items within each action, but keeps one list of output parameters per number for the whole statement
/// (`multiexpr_params`, set by `build_subplan`, read by `fix_param_node`): the last action with an item of
/// that number provides them.
fn last_row_sources(m: &BoundMerge) -> Vec<&Assignment> {
    let mut last: Vec<&Assignment> = Vec::new();
    for w in &m.whens {
        let MergeActionKind::Update { assignments } = &w.action else { continue };
        for (i, a) in assignments.iter().filter(|a| row_source(a).is_some()).enumerate() {
            match last.get_mut(i) {
                Some(slot) => *slot = a,
                None => last.push(a),
            }
        }
    }
    last
}

/// Whether item `number` (from 1) `a` of an action takes its values from `last`, planned as `row`. A
/// correlated `last` sets its parameters only when its own action runs, and parameters of another type
/// are not values of the column at all: what PostgreSQL then reads is leftover memory, so the item
/// keeps its own sub-select.
fn reads_last_row(a: &Assignment, last: &Assignment, row: &BoundExpr, number: usize) -> Result<bool> {
    if std::ptr::eq(a, last) {
        return Ok(true);
    }
    if a.targets.len() > last.targets.len() {
        let id = (number << 16) + last.targets.len() + 1;
        return Err(PgError::internal(format!("unexpected PARAM_MULTIEXPR ID: {id}")));
    }
    let uncorrelated = matches!(&row.kind, ExprKind::SubPlan(p) if p.args.is_empty());
    Ok(uncorrelated && a.targets.iter().zip(&last.targets).all(|(t, l)| t.ty.oid == l.ty.oid))
}

/// MERGE.
/// `input` with the constant `marker` appended to its columns; NULL after an outer join means no row.
fn with_marker(st: &PlannerState, input: LogicalPlan, marker: BoundExpr, name: &str) -> LogicalPlan {
    let mut vars = input.vars.clone();
    vars.push(marker);
    let mut out = input.out.clone();
    out.push(OutCol { name: name.to_string(), ty: TypeId::BOOL });
    let rels = input.rels.clone();
    let n_visible = vars.len();
    LogicalPlan {
        node: LogicalNode::Project(Box::new(LogicalProject { input, exprs: vars.clone(), n_visible, has_srf: false })),
        vars,
        out,
        rels,
        level: st.current_level(),
    }
}

pub fn plan_merge(st: &mut PlannerState, m: &BoundMerge) -> Result<PlanNode> {
    with_ctes(st, &m.ctes, |st| {
        let pulled = crate::pull_up::pull_up_merge(st, m)?;
        let m = pulled.as_ref().unwrap_or(m);
        in_level(st, &m.range_table, |st| {
            crate::placeholder::register(st, &m.range_table)?;
            plan_merge_inner(st, m)
        })
    })
}

fn same_col(v: &BoundExpr, c: &ColumnRef) -> bool {
    matches!(&v.kind, ExprKind::Column(vc) if vc.levels_up == 0 && vc.rt_index == c.rt_index && vc.attnum == c.attnum)
}

/// When the MERGE source is a single plain heap table (not a catalog, view, or partitioned/inherited
/// table), its own `ctid` serves as the source presence marker instead of a synthetic `true` column.
/// This matches PostgreSQL and lets the optimizer plan the source scan directly (including index-ordered
/// `Merge Left Join`).
fn plain_source_table(st: &PlannerState, m: &BoundMerge) -> Option<u32> {
    let pgarbor_sql::ir::FromItem::Range(rt) = m.source else { return None };
    let entry = m.range_table.get(rt.checked_sub(1)? as usize)?;
    let pgarbor_sql::ir::RangeKind::Relation { oid, .. } = entry.kind else { return None };
    if oid < pgarbor_common::FIRST_NORMAL_OID || is_triggered_view(&m.range_table, rt) {
        return None;
    }
    let snap = st.ctx.env.snapshot();
    let rel = snap.relation(oid)?;
    if !rel.kind.has_storage() || snap.is_partitioned(oid) || snap.inheritance_tree(oid).len() > 1 {
        return None;
    }
    Some(rt)
}

/// For an INNER-only MERGE (`WHEN MATCHED` only) whose source is a pure inner-join tree of plain
/// heap tables, collect the source leaf scans and join quals so the target and source relations can
/// be joined in one flat join problem (matching PG 18.7 `transform_MERGE_to_join`, e.g. `merge:2484`
/// choosing `s2 JOIN (t JOIN s1)` instead of locking `t` on the outside behind a marker `Project`).
fn inner_source_marker_rt(st: &PlannerState, m: &BoundMerge) -> Option<u32> {
    fn first_plain_leaf(st: &PlannerState, m: &BoundMerge, item: &pgarbor_sql::ir::FromItem) -> Option<u32> {
        match item {
            pgarbor_sql::ir::FromItem::Range(rt) => {
                let entry = m.range_table.get((*rt).checked_sub(1)? as usize)?;
                let pgarbor_sql::ir::RangeKind::Relation { oid, .. } = entry.kind else { return None };
                if oid < pgarbor_common::FIRST_NORMAL_OID || is_triggered_view(&m.range_table, *rt) {
                    return None;
                }
                let snap = st.ctx.env.snapshot();
                let rel = snap.relation(oid)?;
                if !rel.kind.has_storage() || snap.is_partitioned(oid) || snap.inheritance_tree(oid).len() > 1 {
                    return None;
                }
                Some(*rt)
            }
            pgarbor_sql::ir::FromItem::Join(j) if j.kind == pgarbor_sql::ir::JoinKind::Inner => {
                let left = first_plain_leaf(st, m, &j.left)?;
                let _ = first_plain_leaf(st, m, &j.right)?;
                Some(left)
            }
            _ => None,
        }
    }
    match &m.source {
        pgarbor_sql::ir::FromItem::Join(j) if j.kind == pgarbor_sql::ir::JoinKind::Inner => {
            first_plain_leaf(st, m, &m.source)
        }
        _ => None,
    }
}

/// Flatten a pure non-lateral `Inner` `LogicalJoin` tree into leaf plans and accumulated quals.
fn flatten_inner_join(lp: LogicalPlan, items: &mut Vec<LogicalPlan>, quals: &mut Vec<BoundExpr>) -> bool {
    match lp.node {
        LogicalNode::Join(j) if j.join_type == JoinType::Inner && !j.lateral => {
            let left_ok = flatten_inner_join(j.left, items, quals);
            let right_ok = flatten_inner_join(j.right, items, quals);
            if left_ok && right_ok {
                quals.extend(j.quals);
                true
            } else {
                false
            }
        }
        LogicalNode::Scan(_) => {
            items.push(lp);
            true
        }
        _ => false,
    }
}

/// System columns that the join, the actions and RETURNING take from the MERGE input. RETURNING reads those
/// of the target from the changed row.
fn input_extras(m: &BoundMerge, source_rowid_rt: Option<u32>) -> Result<build::ScanExtras> {
    let mut read: Vec<&BoundExpr> = vec![&m.join_condition];
    read.extend(&m.target_quals);
    for w in &m.whens {
        read.extend(&w.condition);
        match &w.action {
            MergeActionKind::Update { assignments } => read.extend(assignments.iter().map(|a| &a.value)),
            MergeActionKind::Insert { values, .. } => read.extend(values),
            MergeActionKind::Delete | MergeActionKind::DoNothing => {}
        }
    }
    let mut extras = build::dml_extras(&m.range_table, std::slice::from_ref(&m.source), &read)?;
    let returned: Vec<&BoundExpr> = m.returning.iter().map(|t| &t.expr).collect();
    let returned = build::dml_extras(&[], &[], &returned)?;
    extras.system.extend(returned.system.into_iter().filter(|(rt, _)| *rt != m.target_rt));
    extras.identity.extend(returned.identity.into_iter().filter(|(rt, _)| *rt != m.target_rt));
    extras.rowid.push(m.target_rt);
    if let Some(src_rt) = source_rowid_rt {
        extras.rowid.push(src_rt);
    }
    Ok(extras)
}

fn plan_merge_inner(st: &mut PlannerState, m: &BoundMerge) -> Result<PlanNode> {
    let target = &m.target;
    let ncols = target.columns.len() as u32;
    st.note_relation(target.oid)?;

    let by_source = m.whens.iter().any(|w| w.match_kind == MergeMatchKind::NotMatchedBySource);
    let by_target = m.whens.iter().any(|w| w.match_kind == MergeMatchKind::NotMatchedByTarget);

    // Target scan (with rowid) and the source (using `src.ctid` as presence marker when possible,
    // otherwise wrapped with a synthetic `true` marker column).
    let source_rowid_rt = plain_source_table(st, m)
        .or_else(|| (!by_source && !by_target).then(|| inner_source_marker_rt(st, m)).flatten());
    let extras = input_extras(m, source_rowid_rt)?;
    let mut scan = build::build_range_scan(st, &m.range_table, m.target_rt, &extras)?;
    if is_triggered_view(&m.range_table, m.target_rt) {
        let quals = m.target_quals.iter().cloned().flat_map(crate::simplify::split_conjuncts).collect();
        scan.quals.extend(crate::simplify::simplify_quals(st, quals)?);
    } else if !m.target_quals.is_empty() {
        scan.policies = crate::qual_order::policies(st, m.target_quals.clone())?;
    }
    // The rows of a system catalog have no rowid either: the executor finds them by OID.
    let catalog = matches!(scan.source, crate::logical::ScanSource::Table { is_virtual: true, .. });
    scan.with_rowid &= !catalog;
    let mut target_lp = build::scan_to_plan(st, &m.range_table, scan)?;
    build::add_table_identity(&mut target_lp, &extras.identity, by_target);
    // The rows of a view or a catalog have no rowid: a marker of their own tells whether a target row joined.
    let target_marker = (catalog || is_triggered_view(&m.range_table, m.target_rt)).then(|| BoundExpr::bool_const(false));
    if let Some(marker) = &target_marker {
        target_lp = with_marker(st, target_lp, marker.clone(), "?merge_target?");
    }
    let mut source_lp = build::build_from_item(st, &m.range_table, &m.source, &extras)?;
    build::add_table_identity(&mut source_lp, &extras.identity, by_source);
    // Drop useless one-row placeholders from pulled-up FROM-less source subqueries (e.g.
    // `(SELECT stable_one() + 1 AS pid) q JOIN part_abc_2 pt2 ON q.pid = pt2.a`) before
    // `with_marker` wraps `source_lp` in a `Project` that `one_row::drop_one_rows` won't enter.
    if st.has_one_rows {
        source_lp = crate::one_row::drop_one_rows(st, source_lp)?;
        source_lp = pushdown::push_down_quals(st, source_lp, Vec::new())?;
    }
    // Evaluate any PlaceHolderVars from a pulled-up nullable source before wrapping it with the marker
    // projection, so they stay below the LEFT/FULL join instead of lifting above it.
    if let Some(with_phv) = crate::placeholder::in_projections(st, &source_lp)? {
        source_lp = with_phv;
    }
    let marker = BoundExpr::bool_const(true);
    let level = st.current_level();
    // Only use `src.ctid` as the source presence marker when the source scan stays unwrapped and
    // carries no computed/virtual/system/identity columns that drop `ROWID_ATTNUM`.
    let source_rowid_rt = source_rowid_rt.filter(|src_rt| {
        let ok_shape = if !by_source && !by_target && matches!(&source_lp.node, LogicalNode::Join(_)) {
            let mut cur = &source_lp;
            fn all_inner_scans(lp: &LogicalPlan, level: u32, st: &PlannerState) -> bool {
                match &lp.node {
                    LogicalNode::Join(j) => {
                        j.join_type == JoinType::Inner
                            && !j.lateral
                            && all_inner_scans(&j.left, level, st)
                            && all_inner_scans(&j.right, level, st)
                    }
                    LogicalNode::Scan(_) => !lp.rels.iter().any(|rt| st.computed.contains_key(&(level, *rt))),
                    _ => false,
                }
            }
            let _ = &mut cur;
            all_inner_scans(&source_lp, level, st)
        } else {
            matches!(&source_lp.node, LogicalNode::Scan(s) if s.with_rowid)
                && !source_lp.rels.iter().any(|rt| st.computed.contains_key(&(level, *rt)))
        };
        ok_shape
            && !extras.identity.iter().any(|(rt, _)| rt == src_rt)
            && !extras.system.iter().any(|(rt, _)| rt == src_rt)
    });
    // Process sub-links in the ON condition once before planning the join so `MergeSpec::on_condition`
    // reuses the same `SubPlan` IDs as the join instead of creating duplicate sub-plans.
    let join_quals = {
        let qs = simplify::simplify_quals(st, simplify::split_conjuncts(m.join_condition.clone()))?;
        subplan::process_sublinks_in(st, qs)?
    };
    let quals = join_quals.clone();
    // When `pull_up_merge` reduced an INNER-join source to a bare one-row placeholder with no columns or
    // PlaceHolderVars, push the inlined join condition straight onto the target scan (matching PG 18.7).
    let bare_one_row = !by_source
        && !by_target
        && source_lp.vars.is_empty()
        && !source_lp.rels.iter().any(|rt| st.computed.contains_key(&(level, *rt)))
        && matches!(&source_lp.node, LogicalNode::Scan(s) if matches!(s.source, ScanSource::OneRow) && s.quals.is_empty());
    let input = if bare_one_row {
        let target_lp = pushdown::push_down_quals(st, target_lp, quals)?;
        let scan_node = planner::plan_logical(st, &target_lp)?;
        // Wrap the physical scan directly so `ROWID_ATTNUM` appended by `SeqScan`/`IndexScan` is preserved
        // (`scan_to_plan` does not carry `ROWID_ATTNUM` in `LogicalPlan::vars`).
        let mut exprs: Vec<BoundExpr> = scan_node
            .vars
            .iter()
            .enumerate()
            .map(|(i, v)| BoundExpr::input_ref(i as u32, v.ty))
            .collect();
        exprs.push(marker.clone());
        let mut vars = scan_node.vars.clone();
        vars.push(marker.clone());
        let mut out = scan_node.out.clone();
        out.push(OutCol { name: "?merge_source?".to_string(), ty: TypeId::BOOL });
        let (est, scan_level, ordering) = (scan_node.est, scan_node.level, scan_node.ordering.clone());
        let mut wrapped = st.new_node(NodeKind::Project(Box::new(ProjectNode::new(scan_node, exprs))), out);
        wrapped.vars = vars;
        wrapped.est = est;
        wrapped.level = scan_level;
        wrapped.ordering = ordering;
        wrapped
    } else if !by_source && !by_target && source_rowid_rt.is_some() && matches!(&source_lp.node, LogicalNode::Join(_)) {
        let mut items = vec![target_lp.clone()];
        let mut flat_quals = quals.clone();
        let joined = if flatten_inner_join(source_lp.clone(), &mut items, &mut flat_quals) {
            let (mut tree, rem) = crate::join::order_join_tree(st, items, flat_quals)?;
            if !rem.is_empty() {
                tree = pushdown::push_down_quals(st, tree, rem)?;
            } else {
                tree = pushdown::push_down_quals(st, tree, Vec::new())?;
            }
            tree
        } else {
            let mut vars = target_lp.vars.clone();
            vars.extend(source_lp.vars.iter().cloned());
            let mut out = target_lp.out.clone();
            out.extend(source_lp.out.iter().cloned());
            let mut rels = target_lp.rels.clone();
            rels.extend(source_lp.rels.iter().copied());
            rels.sort_unstable();
            rels.dedup();
            let j = LogicalPlan {
                node: LogicalNode::Join(Box::new(LogicalJoin { join_type: JoinType::Inner, left: target_lp, right: source_lp, quals, lateral: false, above: None, from_list: None })),
                vars,
                out,
                rels,
                level,
            };
            pushdown::push_down_quals(st, j, Vec::new())?
        };
        planner::plan_logical(st, &joined)?
    } else {
        let source_lp = if source_rowid_rt.is_some() {
            source_lp
        } else {
            with_marker(st, source_lp, marker.clone(), "?merge_source?")
        };
        let (left, right, join_type) = match (by_source, by_target) {
            (false, false) => (target_lp, source_lp, JoinType::Inner),
            (true, false) => (target_lp, source_lp, JoinType::Left),
            (false, true) => (source_lp, target_lp, JoinType::Left),
            (true, true) => (target_lp, source_lp, JoinType::Full),
        };
        let mut vars = left.vars.clone();
        vars.extend(right.vars.iter().cloned());
        let mut out = left.out.clone();
        out.extend(right.out.iter().cloned());
        let mut rels = left.rels.clone();
        rels.extend(right.rels.iter().copied());
        rels.sort_unstable();
        rels.dedup();
        let joined = LogicalPlan {
            node: LogicalNode::Join(Box::new(LogicalJoin { join_type, left, right, quals, lateral: false, above: None, from_list: None })),
            vars,
            out,
            rels,
            level,
        };
        // A condition of ON that reads one side only filters that side's scan, where the join keeps no row for failing it.
        // The executor checks the whole condition again against a target row that changed meanwhile.
        let joined = pushdown::push_down_quals(st, joined, Vec::new())?;
        planner::plan_logical(st, &joined)?
    };

    // Slots of the physical join output.
    let in_vars: Vec<BoundExpr> = input.vars.clone();
    let width = in_vars.len() as u32;
    if width == 0 {
        return Err(PgError::internal("MERGE input has no layout"));
    }
    let rowid_slot = in_vars
        .iter()
        .position(|v| match &target_marker {
            Some(marker) => v == marker,
            None => matches!(&v.kind, ExprKind::Column(c) if c.levels_up == 0 && c.rt_index == m.target_rt && c.attnum == planner::ROWID_ATTNUM),
        })
        .ok_or_else(|| PgError::unimplemented("PLN-17", "MERGE with this join shape (target on the nullable side of a swapped join)"))? as u32;
    let marker_slot = in_vars
        .iter()
        .position(|v| match source_rowid_rt {
            Some(src_rt) if !bare_one_row => {
                matches!(&v.kind, ExprKind::Column(c) if c.levels_up == 0 && c.rt_index == src_rt && c.attnum == planner::ROWID_ATTNUM)
            }
            _ => *v == marker,
        })
        .ok_or_else(|| PgError::unimplemented("PLN-17", "MERGE with this join shape (source marker not exposed)"))? as u32;
    let input_map = |c: &ColumnRef| -> Result<u32> {
        if c.levels_up != 0 {
            return Err(PgError::internal("unexpected outer column reference in MERGE"));
        }
        match in_vars.iter().position(|v| same_col(v, c)) {
            Some(p) => Ok(p as u32),
            None => Err(PgError::unimplemented(
                "PLN-17",
                "this column reference in a MERGE expression (whole-row or tableoid)",
            )),
        }
    };

    let target_slots: Vec<Option<u32>> = target
        .columns
        .iter()
        .map(|c| {
            let probe = ColumnRef { levels_up: 0, rt_index: m.target_rt, attnum: c.attnum, pos: 0 };
            if c.dropped { None } else { in_vars.iter().position(|v| same_col(v, &probe)).map(|p| p as u32) }
        })
        .collect();
    let versions = [(m.target_rt, false), (m.old_rt, true), (m.new_rt, true)];
    let rows = WholeRows { target, versions: &versions, input: &in_vars };
    let on_condition = match join_quals.len() {
        0 => None,
        1 => match join_quals.into_iter().next() {
            Some(c) => Some(remap_columns(rows.spell_out(c)?, &input_map)?),
            None => None,
        },
        _ => {
            let c = BoundExpr::new(ExprKind::Bool(Box::new(BoolExpr { op: BoolOp::And, args: join_quals })), TypeId::BOOL);
            Some(remap_columns(rows.spell_out(c)?, &input_map)?)
        }
    };
    let row_sources = last_row_sources(m);
    let mut planned_rows: Vec<Option<BoundExpr>> = vec![None; row_sources.len()];
    let mut actions: Vec<MergePlanAction> = Vec::with_capacity(m.whens.len());
    for w in &m.whens {
        // PG `planner.c:981-988` preprocesses `action->targetList` before `action->qual`.
        let kind = match &w.action {
            MergeActionKind::DoNothing => MergePlanActionKind::DoNothing,
            MergeActionKind::Delete => MergePlanActionKind::Delete,
            MergeActionKind::Update { assignments } => {
                check_update_targets(target, assignments)?;
                let mut pairs = Vec::new();
                let mut number = 0;
                for a in assignments {
                    if row_source(a).is_none() {
                        pairs.extend(lower_assignment(st, target, a)?);
                        continue;
                    }
                    let last = row_sources.get(number).copied().unwrap_or(a);
                    // PG plans every item's sub-select, also one whose row another item replaces.
                    let own = if std::ptr::eq(a, last) { None } else { Some(plan_row_source(st, a)?) };
                    let row = match planned_rows.get(number).cloned().flatten() {
                        Some(row) => row,
                        None => plan_row_source(st, last)?,
                    };
                    if let Some(slot) = planned_rows.get_mut(number) {
                        *slot = Some(row.clone());
                    }
                    number += 1;
                    let whole = if reads_last_row(a, last, &row, number)? { &row } else { own.as_ref().unwrap_or(&row) };
                    pairs.extend(assign_fields(st, target, a, whole)?);
                }
                let mut mapped = Vec::with_capacity(pairs.len());
                for (attnum, e) in pairs {
                    mapped.push((attnum, remap_columns(rows.spell_out(e)?, &input_map)?));
                }
                let generated = generated_exprs(st, target)?;
                MergePlanActionKind::Update(UpdateSpec { assignments: mapped, generated, carried: Vec::new() })
            }
            MergeActionKind::Insert { columns, values, overriding } => {
                let mut kept_cols: Vec<i16> = Vec::with_capacity(columns.len());
                let mut kept_vals: Vec<BoundExpr> = Vec::with_capacity(columns.len());
                for (attnum, v) in columns.iter().zip(values.iter()) {
                    let col = column_of(target, *attnum)?;
                    if *overriding == Some(Overriding::User) && col.identity.is_some() {
                        continue;
                    }
                    let e = lower_value(st, v.clone(), target, *attnum)?;
                    kept_vals.push(remap_columns(rows.spell_out(e)?, &input_map)?);
                    kept_cols.push(*attnum);
                }
                let mut defaults = Vec::new();
                for col in target.columns.iter() {
                    if col.dropped || kept_cols.contains(&col.attnum) {
                        continue;
                    }
                    if matches!(col.generated, Some((GeneratedKind::Stored, _))) {
                        continue;
                    }
                    let e = default_expr(st, target, col.attnum)?;
                    let e = simplify::simplify_expr(st, e)?;
                    defaults.push((col.attnum, e));
                }
                let generated = generated_exprs(st, target)?;
                MergePlanActionKind::Insert {
                    values: kept_vals,
                    spec: InsertSpec { columns: kept_cols, defaults, supplied_checks: Vec::new(), generated, on_conflict: None },
                }
            }
        };
        let condition = match &w.condition {
            Some(c) => {
                let c = simplify::simplify_expr(st, c.clone())?;
                let c = subplan::process_sublinks(st, c)?;
                Some(remap_columns(rows.spell_out(c)?, &input_map)?)
            }
            None => None,
        };
        actions.push(MergePlanAction { match_kind: w.match_kind, condition, kind });
    }

    let (target_rt, old_rt, new_rt, action_rt) = (m.target_rt, m.old_rt, m.new_rt, m.action_rt);
    let mut system = returning_system(&m.returning, &[target_rt, old_rt, new_rt])?;
    let reads_tableoid = |e: &BoundExpr| {
        matches!(&e.kind, ExprKind::Column(c) if c.levels_up == 0 && c.rt_index == target_rt && c.attnum == TABLEOID_ATTNUM)
    };
    if m.returning.iter().any(|t| t.expr.any(&mut |e| reads_tableoid(e))) {
        system.push(TABLEOID_ATTNUM);
    }
    let system_slot = |c: &ColumnRef| -> Option<u32> {
        let row = [target_rt, old_rt, new_rt].iter().position(|rt| *rt == c.rt_index)? as u32;
        let k = system.iter().position(|a| *a == c.attnum)? as u32;
        Some(3 * ncols + width + 3 + row * system.len() as u32 + k)
    };
    // RETURNING input: image ++ old ++ new ++ input row ++ [action, old tableoid, new tableoid] ++
    // system columns of the image, of old and of new.
    let ret_map = |c: &ColumnRef| -> Result<u32> {
        if c.levels_up != 0 {
            return Err(PgError::internal("unexpected outer column reference in MERGE RETURNING"));
        }
        // The relation OID of a row version, NULL when the row does not exist.
        if c.attnum == TABLEOID_ATTNUM && (c.rt_index == old_rt || c.rt_index == new_rt) {
            return Ok(3 * ncols + width + if c.rt_index == old_rt { 1 } else { 2 });
        }
        if let Some(slot) = system_slot(c) {
            return Ok(slot);
        }
        let attslot = |c: &ColumnRef| -> Result<u32> {
            if c.attnum < 1 || c.attnum as u32 > ncols {
                return Err(PgError::internal(format!("column reference {} is outside the MERGE RETURNING row", c.attnum)));
            }
            Ok(c.attnum as u32 - 1)
        };
        if c.rt_index == target_rt {
            attslot(c)
        } else if c.rt_index == old_rt {
            Ok(ncols + attslot(c)?)
        } else if c.rt_index == new_rt {
            Ok(2 * ncols + attslot(c)?)
        } else if c.rt_index == action_rt {
            Ok(3 * ncols + width)
        } else {
            Ok(3 * ncols + input_map(c)?)
        }
    };
    let (returning, out) = lower_returning(st, &m.returning, &rows, &ret_map)?;
    let level = st.current_level();
    st.dml_rows.entry(level).or_default().merge_returning(
        &ModifyTarget { table: table_ref(target, &target.name), rt: target_rt, members: Vec::new(), meta: target.clone(), checks: Vec::new(), wco: Vec::new() },
        [target_rt, old_rt, new_rt, action_rt],
        &in_vars,
        &system,
    );

    let table = table_ref(target, &target_alias(&m.range_table, m.target_rt, &target.name));
    let mut members = Vec::new();
    crate::inherit::changed_members(st, &input, m.target_rt, &mut members);
    let node = ModifyTableNode {
        op: ModifyOp::Merge,
        target: ModifyTarget { table, rt: m.target_rt, members, meta: target.clone(), checks: target_checks(target)?, wco: crate::build_dml::target_wco(st, target)? },
        input,
        rowid_slot: Some(rowid_slot),
        insert: None,
        update: None,
        returning,
        returning_extra_from: None,
        target_system: crate::build_dml::target_system(&in_vars, 0, m.target_rt),
        returning_system: system,
        returning_versions: false,
        returning_routed_system: crate::build_dml::reads_routed_system(st, m.target.oid, &m.returning, &[target_rt, new_rt])?,
        returning_routed_old_system: crate::build_dml::reads_routed_system(st, m.target.oid, &m.returning, &[old_rt])?,
        merge: Some(MergeSpec { source_marker_slot: marker_slot, target_slots, on_condition, actions }),
    };
    Ok(st.new_node(NodeKind::ModifyTable(Box::new(node)), out))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use pgarbor_catalog::model::RelKind;
    use pgarbor_catalog::testing;
    use pgarbor_common::Oid;
    use pgarbor_sql::ir::{
        AccessNeeded, AssignTarget, BoundMergeWhen, BoundQuery, BoundSelect, ColumnMark, FromItem, OpExpr, OpRef,
        OutputColumn, QueryBody, RangeColumn, RangeEntry, RangeKind, SubLink, SubLinkKind, TargetColumn, TargetEntry,
        TargetTable,
    };
    use pgarbor_types::catalog_data::Volatility;
    use pgarbor_types::Datum;

    use super::*;
    use crate::context::{PlanContext, PlanOptions};

    const INT4: Oid = 23;
    const INT4_EQ: Oid = 96;
    const INT4_LT: Oid = 97;

    fn scalar_sublink(val: i32) -> BoundExpr {
        let mut sel = BoundSelect::empty();
        sel.target_list.push(TargetEntry {
            expr: BoundExpr::new(ExprKind::Const(Datum::Int4(val)), TypeId::INT4),
            name: "x".to_string(),
            junk: false,
            origin: None,
        });
        let query = BoundQuery {
            ctes: Vec::new(),
            body: QueryBody::Select(Box::new(sel)),
            output: vec![OutputColumn { name: "x".to_string(), ty: TypeId::INT4, origin: None }],
            order_by: Vec::new(),
            limit: None,
            offset: None,
            limit_with_ties: false,
            limit_all: false,
            locking: Vec::new(),
        };
        BoundExpr::new(
            ExprKind::SubLink(Box::new(SubLink {
                kind: SubLinkKind::Scalar,
                test: None,
                ops: Vec::new(),
                eq_ops: Vec::new(),
                subquery: Arc::new(query),
            })),
            TypeId::INT4,
        )
    }

    fn binop(name: &str, oid: Oid, l: BoundExpr, r: BoundExpr) -> BoundExpr {
        let op = OpRef {
            op: oid,
            proc: 0,
            name: name.to_string(),
            volatility: Volatility::Immutable,
            strict: true,
            collation: 0,
        };
        BoundExpr::new(ExprKind::Op(Box::new(OpExpr { op, args: vec![l, r] })), TypeId::BOOL)
    }

    fn rel_entry(oid: Oid, name: &str, alias: &str) -> RangeEntry {
        RangeEntry {
            kind: RangeKind::Relation {
                oid,
                schema: "public".to_string(),
                name: name.to_string(),
                rel_kind: RelKind::Table,
                only: false,
                pseudo: None,
                sample: None,
            },
            alias: alias.to_string(),
            written_alias: true,
            columns: vec![RangeColumn {
                name: "a".to_string(),
                ty: TypeId::INT4,
                dropped: false,
                mark: ColumnMark::Plain,
            }],
            lateral: false,
            visible: true,
            access: AccessNeeded {
                select: true,
                insert: false,
                update: false,
                delete: false,
                select_cols: vec![1],
                insert_cols: Vec::new(),
                update_cols: Vec::new(),
                check_as: None,
                view: None,
                rls_wrapper: false,
                lock: false,
            },
        }
    }

    #[test]
    fn merge_on_sublink_planned_once_and_action_before_condition() -> Result<()> {
        let (env, oids) = testing::with_tables(&[("tgt", &[("a", INT4)]), ("src", &[("a", INT4)])])?;
        let ctx = PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: PlanOptions::default(),
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let mut st = PlannerState::new(&ctx);
        let t_a = BoundExpr::column(0, 1, 1, TypeId::INT4);
        let s_a = BoundExpr::column(0, 2, 1, TypeId::INT4);
        let merge = BoundMerge {
            target: TargetTable {
                oid: oids[0],
                namespace: 2200,
                schema: "public".to_string(),
                name: "tgt".to_string(),
                kind: RelKind::Table,
                columns: vec![TargetColumn {
                    attnum: 1,
                    name: "a".to_string(),
                    ty: TypeId::INT4,
                    dropped: false,
                    not_null: false,
                    collation: 0,
                    default: None,
                    identity: None,
                    generated: None,
                }],
                checks: Vec::new(),
                wco: Vec::new(),
                check_as: None,
                requires: Vec::new(),
            },
            target_rt: 1,
            range_table: vec![rel_entry(oids[0], "tgt", "t"), rel_entry(oids[1], "src", "s")],
            ctes: Vec::new(),
            source: FromItem::Range(2),
            join_condition: BoundExpr::new(
                ExprKind::Bool(Box::new(BoolExpr {
                    op: BoolOp::And,
                    args: vec![
                        binop("=", INT4_EQ, t_a.clone(), s_a),
                        binop("<", INT4_LT, t_a.clone(), scalar_sublink(10)),
                    ],
                })),
                TypeId::BOOL,
            ),
            target_quals: Vec::new(),
            whens: vec![BoundMergeWhen {
                match_kind: MergeMatchKind::Matched,
                condition: Some(binop("<", INT4_LT, t_a, scalar_sublink(30))),
                action: MergeActionKind::Update {
                    assignments: vec![Assignment {
                        targets: vec![AssignTarget { attnum: 1, name: "a".to_string(), ty: TypeId::INT4 }],
                        value: scalar_sublink(20),
                    }],
                },
            }],
            returning: Vec::new(),
            action_rt: 3,
            old_rt: 4,
            new_rt: 5,
        };
        let node = plan_merge(&mut st, &merge)?;
        // Exactly 3 sub-plans: ON (0), UPDATE action (1), WHEN condition (2) — no duplicate ON sub-plan.
        assert_eq!(st.subplans.len(), 3, "expected 3 subplans, got {}", st.subplans.len());
        let NodeKind::ModifyTable(mt) = node.kind else {
            return Err(PgError::internal("expected ModifyTable"));
        };
        let spec = mt.merge.ok_or_else(|| PgError::internal("expected MergeSpec"))?;
        let mut on_ids = Vec::new();
        if let Some(on) = &spec.on_condition {
            on.walk(&mut |e| {
                if let ExprKind::SubPlan(sp) = &e.kind {
                    on_ids.push(sp.plan_id);
                }
                true
            });
        }
        assert_eq!(on_ids, vec![0]);
        let mut act_ids = Vec::new();
        if let MergePlanActionKind::Update(u) = &spec.actions[0].kind {
            u.assignments[0].1.walk(&mut |e| {
                if let ExprKind::SubPlan(sp) = &e.kind {
                    act_ids.push(sp.plan_id);
                }
                true
            });
        }
        let mut cond_ids = Vec::new();
        if let Some(c) = &spec.actions[0].condition {
            c.walk(&mut |e| {
                if let ExprKind::SubPlan(sp) = &e.kind {
                    cond_ids.push(sp.plan_id);
                }
                true
            });
        }
        assert_eq!(act_ids, vec![1]);
        assert_eq!(cond_ids, vec![2]);
        Ok(())
    }

    #[test]
    fn merge_source_inner_join_drops_one_row() -> Result<()> {
        let (env, oids) = testing::with_tables(&[("tgt", &[("a", INT4)]), ("src", &[("a", INT4)])])?;
        let ctx = PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: PlanOptions::default(),
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let mut st = PlannerState::new(&ctx);
        let mut q_sel = BoundSelect::empty();
        q_sel.target_list.push(TargetEntry {
            expr: BoundExpr::new(ExprKind::Const(Datum::Int4(2)), TypeId::INT4),
            name: "pid".to_string(),
            junk: false,
            origin: None,
        });
        let q_query = BoundQuery {
            ctes: Vec::new(),
            body: QueryBody::Select(Box::new(q_sel)),
            output: vec![OutputColumn { name: "pid".to_string(), ty: TypeId::INT4, origin: None }],
            order_by: Vec::new(),
            limit: None,
            offset: None,
            limit_with_ties: false,
            limit_all: false,
            locking: Vec::new(),
        };
        let q_entry = RangeEntry {
            kind: RangeKind::Subquery { query: Box::new(q_query) },
            alias: "q".to_string(),
            written_alias: true,
            columns: vec![RangeColumn {
                name: "pid".to_string(),
                ty: TypeId::INT4,
                dropped: false,
                mark: ColumnMark::Plain,
            }],
            lateral: false,
            visible: true,
            access: AccessNeeded::default(),
        };
        let t_a = BoundExpr::column(0, 1, 1, TypeId::INT4);
        let q_pid = BoundExpr::column(0, 2, 1, TypeId::INT4);
        let s_a = BoundExpr::column(0, 3, 1, TypeId::INT4);
        let merge = BoundMerge {
            target: TargetTable {
                oid: oids[0],
                namespace: 2200,
                schema: "public".to_string(),
                name: "tgt".to_string(),
                kind: RelKind::Table,
                columns: vec![TargetColumn {
                    attnum: 1,
                    name: "a".to_string(),
                    ty: TypeId::INT4,
                    dropped: false,
                    not_null: false,
                    collation: 0,
                    default: None,
                    identity: None,
                    generated: None,
                }],
                checks: Vec::new(),
                wco: Vec::new(),
                check_as: None,
                requires: Vec::new(),
            },
            target_rt: 1,
            range_table: vec![rel_entry(oids[0], "tgt", "pt"), q_entry, rel_entry(oids[1], "src", "pt2")],
            ctes: Vec::new(),
            source: FromItem::Join(Box::new(pgarbor_sql::ir::JoinItem {
                kind: pgarbor_sql::ir::JoinKind::Inner,
                left: FromItem::Range(2),
                right: FromItem::Range(3),
                quals: Some(binop("=", INT4_EQ, q_pid, s_a)),
                using: Vec::new(),
                using_alias: None,
                alias: None,
            })),
            join_condition: binop("=", INT4_EQ, t_a, BoundExpr::new(ExprKind::Const(Datum::Int4(3)), TypeId::INT4)),
            target_quals: Vec::new(),
            whens: vec![BoundMergeWhen {
                match_kind: MergeMatchKind::NotMatchedByTarget,
                condition: None,
                action: MergeActionKind::Insert {
                    columns: vec![1],
                    values: vec![BoundExpr::new(ExprKind::Const(Datum::Int4(1)), TypeId::INT4)],
                    overriding: None,
                },
            }],
            returning: Vec::new(),
            action_rt: 4,
            old_rt: 5,
            new_rt: 6,
        };
        let node = plan_merge(&mut st, &merge)?;
        fn has_result(n: &PlanNode) -> bool {
            matches!(n.kind, NodeKind::Result(_)) || n.children().into_iter().any(has_result)
        }
        assert!(!has_result(&node), "expected OneRow Result node to be dropped from MERGE source: {node:?}");
        Ok(())
    }

    #[test]
    fn inner_merge_flattens_join_source_without_synthetic_marker() -> Result<()> {
        let (env, oids) = testing::with_tables(&[
            ("cj_target", &[("tid", INT4)]),
            ("cj_source1", &[("sid1", INT4), ("scat", INT4)]),
            ("cj_source2", &[("sid2", INT4)]),
        ])?;
        let ctx = PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: PlanOptions::default(),
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let mut st = PlannerState::new(&ctx);
        let mk_entry = |oid: Oid, name: &str, alias: &str, cols: &[&str]| RangeEntry {
            kind: RangeKind::Relation {
                oid,
                schema: "public".to_string(),
                name: name.to_string(),
                rel_kind: RelKind::Table,
                only: false,
                pseudo: None,
                sample: None,
            },
            alias: alias.to_string(),
            written_alias: true,
            columns: cols
                .iter()
                .map(|c| RangeColumn { name: (*c).to_string(), ty: TypeId::INT4, dropped: false, mark: ColumnMark::Plain })
                .collect(),
            lateral: false,
            visible: true,
            access: AccessNeeded {
                select: true,
                insert: false,
                update: false,
                delete: false,
                select_cols: (1..=cols.len() as i16).collect(),
                insert_cols: Vec::new(),
                update_cols: Vec::new(),
                check_as: None,
                view: None,
                rls_wrapper: false,
                lock: false,
            },
        };
        let t_tid = BoundExpr::column(0, 1, 1, TypeId::INT4);
        let s2_sid2 = BoundExpr::column(0, 2, 1, TypeId::INT4);
        let s1_sid1 = BoundExpr::column(0, 3, 1, TypeId::INT4);
        let s1_scat = BoundExpr::column(0, 3, 2, TypeId::INT4);
        let merge = BoundMerge {
            target: TargetTable {
                oid: oids[0],
                namespace: 2200,
                schema: "public".to_string(),
                name: "cj_target".to_string(),
                kind: RelKind::Table,
                columns: vec![TargetColumn {
                    attnum: 1,
                    name: "tid".to_string(),
                    ty: TypeId::INT4,
                    dropped: false,
                    not_null: false,
                    collation: 0,
                    default: None,
                    identity: None,
                    generated: None,
                }],
                checks: Vec::new(),
                wco: Vec::new(),
                check_as: None,
                requires: Vec::new(),
            },
            target_rt: 1,
            range_table: vec![
                mk_entry(oids[0], "cj_target", "t", &["tid"]),
                mk_entry(oids[2], "cj_source2", "s2", &["sid2"]),
                mk_entry(oids[1], "cj_source1", "s1", &["sid1", "scat"]),
            ],
            ctes: Vec::new(),
            source: FromItem::Join(Box::new(pgarbor_sql::ir::JoinItem {
                kind: pgarbor_sql::ir::JoinKind::Inner,
                left: FromItem::Range(2),
                right: FromItem::Range(3),
                quals: Some(BoundExpr::new(
                    ExprKind::Bool(Box::new(BoolExpr {
                        op: BoolOp::And,
                        args: vec![
                            binop("=", INT4_EQ, s1_sid1.clone(), s2_sid2),
                            binop("=", INT4_EQ, s1_scat, BoundExpr::new(ExprKind::Const(Datum::Int4(20)), TypeId::INT4)),
                        ],
                    })),
                    TypeId::BOOL,
                )),
                using: Vec::new(),
                using_alias: None,
                alias: None,
            })),
            join_condition: binop("=", INT4_EQ, t_tid, s1_sid1),
            target_quals: Vec::new(),
            whens: vec![BoundMergeWhen {
                match_kind: MergeMatchKind::Matched,
                condition: None,
                action: MergeActionKind::Delete,
            }],
            returning: Vec::new(),
            action_rt: 4,
            old_rt: 5,
            new_rt: 6,
        };
        let node = plan_merge(&mut st, &merge)?;
        let NodeKind::ModifyTable(mt) = node.kind else {
            return Err(PgError::internal("expected ModifyTable"));
        };
        let spec = mt.merge.ok_or_else(|| PgError::internal("expected MergeSpec"))?;
        let marker = mt.input.vars.get(spec.source_marker_slot as usize).cloned();
        assert!(
            matches!(marker.as_ref().map(|e| &e.kind), Some(ExprKind::Column(c)) if c.rt_index == 2 && c.attnum == planner::ROWID_ATTNUM),
            "expected source marker to be s2.ctid, got {marker:?}"
        );
        Ok(())
    }
}
