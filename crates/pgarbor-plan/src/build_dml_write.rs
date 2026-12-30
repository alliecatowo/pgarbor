//! INSERT, UPDATE, and DELETE `ModifyTable` plan builders.

use pgarbor_catalog::model::GeneratedKind;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_sql::ir::{
    Assignment, BoundDelete, BoundExpr, BoundInsert, BoundQuery, BoundUpdate, ColumnRef,
    ConflictAction, ExprKind, InsertSource, Overriding,
};

use super::{
    check_query_insert, check_update_targets, column_of, conflict_slot, default_expr, dml_input,
    dml_input_slot, dml_returning_slot, generated_exprs, input_extras, is_triggered_view,
    lower_assignment, lower_returning, lower_value, reads_routed_system, reject_default,
    remap_columns, returned_system_slot, returning_system, table_ref, target_alias, target_checks,
    target_slot, target_system, target_wco, version_slot, WholeRows,
};
use crate::build;
use crate::carried;
use crate::context::PlannerState;
use crate::plan::{
    ConflictPlanAction, ConflictSpec, InsertSpec, ModifyOp, ModifyTableNode, ModifyTarget,
    NodeKind, OutCol, PlanNode, ProjectNode, ResultNode, UpdateSpec, ValuesScan,
};
use crate::{planner, simplify, subplan};

/// PG `CheckValidResultRel` for the members of the target that the plan reads: a foreign one is a result
/// relation whose handler cannot write. Pruned members are not opened.
fn refuse_foreign_members(st: &PlannerState, target: Oid, node: &PlanNode, verb: &str) -> Result<()> {
    if let NodeKind::ForeignScan(scan) = &node.kind
        && st.ctx.env.inheritance_members(target).contains(&scan.table.oid) {
            return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, format!("cannot {verb} foreign table \"{}\"", scan.table.name)));
        }
    node.children().into_iter().try_for_each(|child| refuse_foreign_members(st, target, child, verb))
}

pub(super) fn plan_insert_inner(st: &mut PlannerState, ins: &BoundInsert) -> Result<PlanNode> {
    let target = &ins.target;
    let ncols = target.columns.len() as u32;
    st.note_relation(target.oid)?;

    // Supplied columns that OVERRIDING USER VALUE discards: their defaults are used instead.
    let mut kept: Vec<usize> = Vec::with_capacity(ins.columns.len());
    for (pos, attnum) in ins.columns.iter().enumerate() {
        let col = column_of(target, *attnum)?;
        if ins.overriding == Some(Overriding::User) && col.identity.is_some() {
            continue;
        }
        kept.push(pos);
    }
    let kept_attnums: Vec<i16> = kept.iter().map(|&p| ins.columns[p]).collect();

    let mut input = match &ins.source {
        InsertSource::Values(rows) => values_input(st, ins, rows, &kept)?,
        InsertSource::Query(q) => {
            check_query_insert(target, &ins.columns, ins.overriding)?;
            query_input(st, q, ins, &kept)?
        }
        InsertSource::DefaultValues => {
            st.new_node(NodeKind::Result(ResultNode { exprs: Vec::new(), one_time_filter: None, unscanned: Vec::new() }), Vec::new())
        }
    };

    // Defaults for every live column the input does not supply (stored generated columns are computed below).
    let mut defaults = Vec::new();
    for col in target.columns.iter() {
        if col.dropped || kept_attnums.contains(&col.attnum) {
            continue;
        }
        if matches!(col.generated, Some((GeneratedKind::Stored, _))) {
            continue;
        }
        let e = default_expr(st, target, col.attnum)?;
        let e = simplify::simplify_expr(st, e)?;
        defaults.push((col.attnum, e));
    }
    let supplied_checks = defer_domain_checks(&mut input, &kept_attnums, &defaults);

    let generated = generated_exprs(st, target)?;

    let on_conflict = match &ins.on_conflict {
        None => None,
        Some(oc) => {
            let mut conflict_system = Vec::new();
            if let ConflictAction::DoUpdate { assignments, where_ } = &oc.action {
                let read: Vec<&BoundExpr> = where_.iter().chain(assignments.iter().map(|a| &a.value)).collect();
                conflict_system = build::dml_extras(&[], &[], &read)?.system_of(1);
            }
            let action = match &oc.action {
                ConflictAction::DoNothing => ConflictPlanAction::DoNothing,
                ConflictAction::DoUpdate { assignments, where_ } => {
                    check_update_targets(target, assignments)?;
                    let mut pairs = Vec::new();
                    for a in assignments {
                        pairs.extend(lower_assignment(st, target, a)?);
                    }
                    let excluded_rt = oc.excluded_rt;
                    st.dml_rows.entry(st.current_level()).or_default().excluded_rt = excluded_rt;
                    let map = |c: &ColumnRef| conflict_slot(c, excluded_rt, ncols, &conflict_system);
                    let rows = WholeRows { target, versions: &[(1, false), (excluded_rt, false)], input: &[] };
                    let mut mapped = Vec::with_capacity(pairs.len());
                    for (attnum, e) in pairs {
                        mapped.push((attnum, remap_columns(rows.spell_out(e)?, &map)?));
                    }
                    let where_ = match where_ {
                        Some(w) => {
                            let w = simplify::simplify_expr(st, w.clone())?;
                            let w = subplan::process_sublinks(st, w)?;
                            reject_default(&w)?;
                            Some(remap_columns(rows.spell_out(w)?, &map)?)
                        }
                        None => None,
                    };
                    ConflictPlanAction::DoUpdate { assignments: mapped, where_ }
                }
            };
            Some(ConflictSpec {
                arbiter_indexes: oc.arbiter.indexes.clone(),
                any_unique: oc.arbiter.any_unique,
                system: conflict_system,
                action,
            })
        }
    };

    // Target relation is range table entry 1 (`ncols`-slot table row for RETURNING).
    // `tableoid` reads the slot the executor appends after the RETURNING input (the relation
    // that stored the row, e.g. the leaf partition; amendment pgarbor-plan-05).
    let system = returning_system(&ins.returning, &[1, ins.old_rt, ins.new_rt])?;
    let level = st.current_level();
    st.dml_rows.entry(level).or_default().returning(1, ins.old_rt, ins.new_rt, Vec::new(), &system);
    let ret_map = |c: &ColumnRef| {
        let base = ncols + 1 + system.len() as u32;
        if let Some(slot) = version_slot(c, ins.old_rt, ins.new_rt, base, ncols, &system) {
            return slot;
        }
        match returned_system_slot(c.attnum, &system).filter(|_| c.levels_up == 0 && c.rt_index == 1) {
            Some(k) => Ok(ncols + k),
            None => target_slot(c, 1, ncols),
        }
    };
    let rows = WholeRows { target, versions: &[(1, false), (ins.old_rt, true), (ins.new_rt, true)], input: &[] };
    let (returning, out) = lower_returning(st, &ins.returning, &rows, &ret_map)?;

    let table = table_ref(target, &target_alias(&ins.range_table, 1, &target.name));
    let members = Vec::new();
    let node = ModifyTableNode {
        op: ModifyOp::Insert,
        target: ModifyTarget { table, rt: 1, members, meta: target.clone(), checks: target_checks(target)?, wco: target_wco(st, target)? },
        input,
        rowid_slot: None,
        insert: Some(InsertSpec { columns: kept_attnums, defaults, supplied_checks, generated, on_conflict }),
        update: None,
        returning,
        returning_extra_from: None,
        target_system: Vec::new(),
        returning_system: system,
        returning_versions: ins.old_rt != 0 || ins.new_rt != 0,
        returning_routed_system: reads_routed_system(st, ins.target.oid, &ins.returning, &[1, ins.new_rt])?,
        returning_routed_old_system: false,
        merge: None,
    };
    Ok(st.new_node(NodeKind::ModifyTable(Box::new(node)), out))
}

/// `true` for a plain `Const` datum that needs no lowering, sub-plan handling, simplification,
/// volatility/SRF checks, or `regclass` dependency recording.
#[inline]
pub(crate) fn is_plain_const(e: &BoundExpr) -> bool {
    matches!(e.kind, ExprKind::Const(_)) && e.ty.oid != pgarbor_types::oids::REGCLASS
}

/// INSERT ... VALUES: a `ValuesScan` over the kept columns, DEFAULT cells replaced by the column default.
fn values_input(st: &mut PlannerState, ins: &BoundInsert, rows: &[Vec<BoundExpr>], kept: &[usize]) -> Result<PlanNode> {
    let target = &ins.target;
    let ncols = kept.len();
    let expected_len = ins.columns.len();
    let identity_kept = ncols == expected_len && kept.iter().enumerate().all(|(i, &p)| i == p);
    let mut out_rows = Vec::with_capacity(rows.len());
    let mut all_const = true;
    for row in rows {
        if row.len() != expected_len {
            return Err(PgError::internal("INSERT VALUES row does not match the column list"));
        }
        if identity_kept && all_const && row.iter().all(is_plain_const) {
            out_rows.push(row.clone());
            continue;
        }
        let mut cells = Vec::with_capacity(ncols);
        for &p in kept {
            let src = &row[p];
            if matches!(src.kind, ExprKind::Const(_)) {
                if all_const && src.ty.oid == pgarbor_types::oids::REGCLASS {
                    all_const = false;
                }
                cells.push(src.clone());
            } else {
                let attnum = ins.columns[p];
                let lowered = lower_value(st, src.clone(), target, attnum)?;
                if all_const && !is_plain_const(&lowered) {
                    all_const = false;
                }
                cells.push(lowered);
            }
        }
        out_rows.push(cells);
    }
    let mut out = Vec::with_capacity(ncols);
    for &p in kept {
        let col = column_of(target, ins.columns[p])?;
        out.push(OutCol { name: col.name.clone(), ty: col.ty });
    }
    // PG: a single-row INSERT ... VALUES has no VALUES range table entry; it plans as a Result over the
    // row's expressions (EXPLAIN shows `Result`, not `Values Scan`).
    if out_rows.len() == 1 {
        let exprs = out_rows.remove(0);
        return Ok(st.new_node(NodeKind::Result(ResultNode { exprs, one_time_filter: None, unscanned: Vec::new() }), out));
    }
    Ok(st.new_node(NodeKind::ValuesScan(ValuesScan::new_const_checked(out_rows, None, all_const)), out))
}

/// PostgreSQL computes the new row's columns in attnum order, so a supplied value's domain check runs
/// after the defaults (`nextval`) of earlier columns: a failing check still consumes their values.
/// Where that order is observable, take the `CoerceToDomain` off the input column and return it as a
/// check for the executor to run between the defaults.
fn defer_domain_checks(input: &mut PlanNode, columns: &[i16], defaults: &[(i16, BoundExpr)]) -> Vec<(i16, BoundExpr)> {
    let mut checks = Vec::new();
    for (k, &attnum) in columns.iter().enumerate() {
        if !defaults.iter().any(|(d, e)| *d < attnum && !matches!(e.kind, ExprKind::Const(_))) {
            continue;
        }
        let rows: Vec<&mut Vec<BoundExpr>> = match &mut input.kind {
            NodeKind::Result(n) => vec![&mut n.exprs],
            NodeKind::Project(n) => vec![&mut n.exprs],
            NodeKind::ValuesScan(n) if n.all_const => break,
            NodeKind::ValuesScan(n) => n.rows.iter_mut().collect(),
            _ => break,
        };
        let domain_of = |e: &BoundExpr| match &e.kind {
            ExprKind::CoerceToDomain(c) => Some(c.domain),
            _ => None,
        };
        let Some(first) = rows.first().and_then(|r| r.get(k)).cloned() else { continue };
        let Some(domain) = domain_of(&first) else { continue };
        if !rows.iter().all(|r| r.get(k).and_then(domain_of) == Some(domain)) {
            continue;
        }
        for row in rows {
            if let Some(ExprKind::CoerceToDomain(c)) = row.get(k).map(|e| &e.kind) {
                row[k] = c.arg.clone();
            }
        }
        if let ExprKind::CoerceToDomain(mut c) = first.kind {
            c.arg = BoundExpr::input_ref(attnum.max(1) as u32 - 1, c.arg.ty);
            checks.push((attnum, BoundExpr::new(ExprKind::CoerceToDomain(c), first.ty)));
        }
    }
    checks
}

/// INSERT ... SELECT: the planned query, projected down to the kept columns when some were overridden.
fn query_input(st: &mut PlannerState, q: &BoundQuery, ins: &BoundInsert, kept: &[usize]) -> Result<PlanNode> {
    let declared = |attnum: &i16| {
        let snap = st.ctx.env.snapshot();
        (*attnum, snap.relation(ins.target.oid).and_then(|r| r.column(*attnum)).and_then(|c| c.compression))
    };
    let targets: Vec<(i16, Option<u8>)> = ins.columns.iter().map(declared).collect();
    // A query with overridden columns is projected below, which drops what would be added.
    let carried = if kept.len() == targets.len() { carried::carried_query(st.ctx.env, q, &targets)? } else { None };
    let added = carried.as_ref().map_or(0, |c| c.output.len() - q.output.len());
    let root = planner::plan_query_node(st, carried.as_ref().unwrap_or(q))?;
    if root.width() != ins.columns.len() + added {
        return Err(PgError::internal("INSERT source width does not match the column list"));
    }
    if kept.len() == ins.columns.len() {
        return Ok(root);
    }
    let mut exprs = Vec::with_capacity(kept.len());
    let mut out = Vec::with_capacity(kept.len());
    for &p in kept {
        let c = root.out.get(p).ok_or_else(|| PgError::internal("INSERT source column is missing"))?;
        exprs.push(BoundExpr::input_ref(p as u32, c.ty));
        out.push(c.clone());
    }
    Ok(st.new_node(NodeKind::Project(Box::new(ProjectNode::new(root, exprs))), out))
}

/// Record columns that appear in a top-level join equality (`target.col = from.col`) in `where_`
/// so `explain.rs` keeps them in `Seq Scan` `Output:` even after equivalence-class simplification
/// replaces the join qual with constant filters (matching PG 18.7 `returning:682`).
pub(crate) const DML_EC_JOIN_LEVEL: &str = "dml_ec_join_level";
pub(crate) const DML_EC_JOIN_TARGET_COLS: &str = "dml_ec_join_target_cols";
pub(crate) const DML_EC_JOIN_FROM_COLS: &str = "dml_ec_join_from_cols";

fn note_dml_ec_join_cols(st: &mut PlannerState, where_: Option<&BoundExpr>, target_rt: u32) {
    let Some(w) = where_ else { return };
    let mut target_mask: u64 = 0;
    let mut from_mask: u64 = 0;
    for q in simplify::split_conjuncts(w.clone()) {
        let ExprKind::Op(o) = &q.kind else { continue };
        if o.args.len() != 2 || o.op.name != "=" {
            continue;
        }
        let (ExprKind::Column(l), ExprKind::Column(r)) = (&o.args[0].kind, &o.args[1].kind) else {
            continue;
        };
        if l.levels_up != 0 || r.levels_up != 0 || l.rt_index == r.rt_index || l.attnum <= 0 || r.attnum <= 0 {
            continue;
        }
        if l.rt_index == target_rt && l.attnum < 64 && r.attnum < 64 {
            target_mask |= 1u64 << l.attnum;
            from_mask |= 1u64 << r.attnum;
        } else if r.rt_index == target_rt && l.attnum < 64 && r.attnum < 64 {
            target_mask |= 1u64 << r.attnum;
            from_mask |= 1u64 << l.attnum;
        }
    }
    if target_mask != 0 || from_mask != 0 {
        st.scratch.insert(DML_EC_JOIN_LEVEL, i64::from(st.current_level()));
        st.scratch.insert(DML_EC_JOIN_TARGET_COLS, target_mask as i64);
        st.scratch.insert(DML_EC_JOIN_FROM_COLS, from_mask as i64);
    }
}

pub(super) fn plan_update_inner(st: &mut PlannerState, upd: &BoundUpdate) -> Result<PlanNode> {
    let target = &upd.target;
    let ncols = target.columns.len() as u32;
    st.note_relation(target.oid)?;
    check_update_targets(target, &upd.assignments)?;

    let carried_reads: Vec<(i16, BoundExpr)> = upd.assignments.iter().filter_map(|a| carried_assignment(st, upd, a)).collect();
    let read: Vec<&BoundExpr> = upd.policies.iter().chain(&upd.where_).chain(upd.assignments.iter().map(|a| &a.value))
        .chain(carried_reads.iter().map(|(_, e)| e))
        .collect();
    let extras = input_extras(st, &upd.range_table, upd.target_rt, &upd.from, &read, &upd.returning)?;
    note_dml_ec_join_cols(st, upd.where_.as_ref(), upd.target_rt);
    st.changed_scan = Some((st.current_level(), upd.target_rt));
    let res = dml_input(st, &upd.range_table, upd.target_rt, &upd.from, &upd.policies, upd.where_.as_ref(), &extras);
    st.changed_scan = None;
    let (input, from_vars) = res?;
    // A constant false WHERE excludes every member, and none is opened.
    if !upd.where_.as_ref().is_some_and(BoundExpr::is_false_const) {
        refuse_foreign_members(st, target.oid, &input, "update")?;
    }

    let mut assignments = Vec::new();
    for a in &upd.assignments {
        assignments.extend(lower_assignment(st, target, a)?);
    }
    let input_map = |c: &ColumnRef| dml_input_slot(c, upd.target_rt, ncols, &from_vars);
    let versions = [(upd.target_rt, false), (upd.old_rt, true), (upd.new_rt, true)];
    let rows = WholeRows { target, versions: &versions, input: &from_vars };
    let mut assign_out = Vec::with_capacity(assignments.len());
    for (attnum, e) in assignments {
        assign_out.push((attnum, remap_columns(rows.spell_out(e)?, &input_map)?));
    }

    let mut carried = Vec::with_capacity(carried_reads.len());
    for (attnum, e) in carried_reads {
        carried.push((attnum, remap_columns(e, &input_map)?));
    }

    let generated = generated_exprs(st, target)?;

    let system = returning_system(&upd.returning, &[upd.target_rt, upd.old_rt, upd.new_rt])?;
    let level = st.current_level();
    st.dml_rows.entry(level).or_default().returning(upd.target_rt, upd.old_rt, upd.new_rt, from_vars.clone(), &system);
    let ret_map = |c: &ColumnRef| {
        let base = ncols + from_vars.len() as u32 + 1 + system.len() as u32;
        version_slot(c, upd.old_rt, upd.new_rt, base, ncols, &system)
            .unwrap_or_else(|| dml_returning_slot(c, upd.target_rt, ncols, &from_vars, &system))
    };
    let (returning, out) = lower_returning(st, &upd.returning, &rows, &ret_map)?;

    let table = table_ref(target, &target_alias(&upd.range_table, upd.target_rt, &target.name));
    let mut members = Vec::new();
    crate::inherit::changed_members(st, &input, upd.target_rt, &mut members);
    let node = ModifyTableNode {
        op: ModifyOp::Update,
        target: ModifyTarget { table, rt: upd.target_rt, members, meta: target.clone(), checks: target_checks(target)?, wco: target_wco(st, target)? },
        input,
        rowid_slot: Some(ncols),
        insert: None,
        update: Some(UpdateSpec { assignments: assign_out, generated, carried }),
        returning,
        returning_extra_from: Some(ncols + 1),
        target_system: if is_triggered_view(&upd.range_table, upd.target_rt) {
            Vec::new()
        } else {
            target_system(&from_vars, ncols + 1, upd.target_rt)
        },
        returning_system: system,
        returning_versions: upd.old_rt != 0 || upd.new_rt != 0,
        returning_routed_system: reads_routed_system(st, upd.target.oid, &upd.returning, &[upd.target_rt, upd.new_rt])?,
        returning_routed_old_system: reads_routed_system(st, upd.target.oid, &upd.returning, &[upd.old_rt])?,
        merge: None,
    };
    let input_rows = node.input.est.rows;
    let mut root = st.new_node(NodeKind::ModifyTable(Box::new(node)), out);
    if input_rows == 0.0 {
        root.est.rows = 0.0;
    }
    Ok(root)
}

/// For `SET column = other_column`: the method the value has now, if the target declares another.
fn carried_assignment(st: &PlannerState, upd: &BoundUpdate, a: &Assignment) -> Option<(i16, BoundExpr)> {
    let ([to], ExprKind::Column(c)) = (a.targets.as_slice(), &a.value.kind) else { return None };
    if c.levels_up != 0 || c.attnum <= 0 {
        return None;
    }
    let declared = st.ctx.env.snapshot().relation(upd.target.oid).and_then(|r| r.column(to.attnum))?.compression;
    let entry = (c.rt_index as usize).checked_sub(1).and_then(|i| upd.range_table.get(i))?;
    carried::differs(st.ctx.env, &entry.kind, c.attnum, declared)
        .then(|| (to.attnum, carried::method_from_row(c.rt_index, c.attnum, a.value.clone())))
}

pub(super) fn plan_delete_inner(st: &mut PlannerState, del: &BoundDelete) -> Result<PlanNode> {
    let target = &del.target;
    let ncols = target.columns.len() as u32;
    st.note_relation(target.oid)?;

    let read: Vec<&BoundExpr> = del.policies.iter().chain(&del.where_).collect();
    let extras = input_extras(st, &del.range_table, del.target_rt, &del.using, &read, &del.returning)?;
    st.changed_scan = Some((st.current_level(), del.target_rt));
    let res = dml_input(st, &del.range_table, del.target_rt, &del.using, &del.policies, del.where_.as_ref(), &extras);
    st.changed_scan = None;
    let (input, from_vars) = res?;
    // A constant false WHERE excludes every member, and none is opened.
    if !del.where_.as_ref().is_some_and(BoundExpr::is_false_const) {
        refuse_foreign_members(st, target.oid, &input, "delete from")?;
    }

    let system = returning_system(&del.returning, &[del.target_rt, del.old_rt, del.new_rt])?;
    let level = st.current_level();
    st.dml_rows.entry(level).or_default().returning(del.target_rt, del.old_rt, del.new_rt, from_vars.clone(), &system);
    let ret_map = |c: &ColumnRef| {
        let base = ncols + from_vars.len() as u32 + 1 + system.len() as u32;
        version_slot(c, del.old_rt, del.new_rt, base, ncols, &system)
            .unwrap_or_else(|| dml_returning_slot(c, del.target_rt, ncols, &from_vars, &system))
    };
    let versions = [(del.target_rt, false), (del.old_rt, true), (del.new_rt, true)];
    let rows = WholeRows { target, versions: &versions, input: &from_vars };
    let (returning, out) = lower_returning(st, &del.returning, &rows, &ret_map)?;

    let table = table_ref(target, &target_alias(&del.range_table, del.target_rt, &target.name));
    let mut members = Vec::new();
    crate::inherit::changed_members(st, &input, del.target_rt, &mut members);
    let node = ModifyTableNode {
        op: ModifyOp::Delete,
        target: ModifyTarget { table, rt: del.target_rt, members, meta: target.clone(), checks: target_checks(target)?, wco: target_wco(st, target)? },
        input,
        rowid_slot: Some(ncols),
        insert: None,
        update: None,
        returning,
        returning_extra_from: Some(ncols + 1),
        target_system: if is_triggered_view(&del.range_table, del.target_rt) {
            Vec::new()
        } else {
            target_system(&from_vars, ncols + 1, del.target_rt)
        },
        returning_system: system,
        returning_versions: del.old_rt != 0 || del.new_rt != 0,
        returning_routed_system: false,
        returning_routed_old_system: false,
        merge: None,
    };
    let input_rows = node.input.est.rows;
    let mut root = st.new_node(NodeKind::ModifyTable(Box::new(node)), out);
    if input_rows == 0.0 {
        root.est.rows = 0.0;
    }
    Ok(root)
}
