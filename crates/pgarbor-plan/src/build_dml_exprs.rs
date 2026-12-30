//! Shared DML target metadata, slot mapping, expression/assignment lowering, generated columns,
//! CHECK/WCO constraints, whole-row expansion, and RETURNING list lowering.

use pgarbor_catalog::model::{GeneratedKind, IdentityKind};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_sql::binder::stored::spell_out_row;
use pgarbor_sql::ir::{
    AssignTarget, Assignment, BoundExpr, CaseArm, CaseExpr, ColumnRef, ExprKind, FieldSelect,
    NullTest, Overriding, RangeEntry, RangeKind, RowExpr, SubLink, SubLinkKind, TargetColumn,
    TargetEntry, TargetTable, WcoKind, WCO_SYSTEM_COLUMNS,
};
use pgarbor_sql::TABLEOID_ATTNUM;
use pgarbor_types::{Datum, TypeId};

use crate::build;
use crate::context::PlannerState;
use crate::plan::{OutCol, TableRef};
use crate::planner::CTID_ATTNUM;
use crate::{simplify, subplan};

/// SQLSTATE 428C9 (`ERRCODE_GENERATED_ALWAYS`).
const GENERATED_ALWAYS: SqlState = SqlState(*b"428C9");
/// SQLSTATE 0A000 (`ERRCODE_FEATURE_NOT_SUPPORTED`).
const FEATURE_NOT_SUPPORTED: SqlState = SqlState(*b"0A000");
/// SQLSTATE 42601 (`ERRCODE_SYNTAX_ERROR`), used for column-count mismatches in multi-column SET.
const SYNTAX_ERROR: SqlState = SqlState(*b"42601");

pub(crate) fn column_of(target: &TargetTable, attnum: i16) -> Result<&TargetColumn> {
    target
        .column(attnum)
        .ok_or_else(|| PgError::internal(format!("attnum {attnum} is not a column of the DML target")))
}

pub(crate) fn table_ref(target: &TargetTable, alias: &str) -> TableRef {
    TableRef {
        check_as: target.check_as,
        select_cols: Vec::new(),
        select_acl: None,
        oid: target.oid,
        schema: target.schema.clone(),
        name: target.name.clone(),
        alias: alias.to_string(),
        ncols: target.columns.len() as u32,
        col_types: target.columns.iter().map(|c| if c.dropped { TypeId::of(0) } else { c.ty }).collect(),
    }
}

/// Whether the target entry `rt` is a view whose INSTEAD OF triggers do the work: its rows come from the
/// view's query and have no rowid.
pub(crate) fn is_triggered_view(entries: &[RangeEntry], rt: u32) -> bool {
    let entry = (rt as usize).checked_sub(1).and_then(|i| entries.get(i));
    entry.is_some_and(|e| matches!(e.kind, RangeKind::Subquery { .. }))
}

/// Alias of range-table entry `rt` (1-based), or `fallback` when the entry is missing.
pub(crate) fn target_alias(entries: &[RangeEntry], rt: u32, fallback: &str) -> String {
    match (rt as usize).checked_sub(1).and_then(|i| entries.get(i)) {
        Some(e) => e.alias.clone(),
        None => fallback.to_string(),
    }
}

/// Record the functions and sequences an expression depends on (plan invalidation).
pub(crate) fn note_expr_deps(st: &mut PlannerState, e: &BoundExpr) {
    let mut funcs: Vec<Oid> = Vec::new();
    let mut seqs: Vec<Oid> = Vec::new();
    e.walk(&mut |x: &BoundExpr| -> bool {
        if let ExprKind::FuncCall(f) = &x.kind {
            funcs.push(f.func);
            if f.name == "nextval"
                && let Some(ExprKind::Const(Datum::Oid(seq))) = f.args.first().map(|a| &a.kind) {
                    seqs.push(*seq);
                }
        }
        true
    });
    for f in funcs {
        if !st.dep_functions.contains(&f) {
            st.dep_functions.push(f);
        }
    }
    for s in seqs {
        st.note_dependency(s);
    }
}

/// Slot of a column of the DML target row (`attnum - 1`). Whole-row references and the system columns
/// of a row that is not read from a scan or changed by the statement are not supported.
pub(crate) fn row_slot(c: &ColumnRef, ncols: u32) -> Result<u32> {
    if c.attnum < 1 {
        return Err(PgError::unimplemented("PLN-17", "whole-row or system column reference in a DML expression"));
    }
    let a = c.attnum as u32;
    if a > ncols {
        return Err(PgError::internal(format!("column reference {a} is outside the DML target row")));
    }
    Ok(a - 1)
}

/// Slot of a reference to the target relation `rt` (level 0) in a row laid out as the table row.
pub(super) fn target_slot(c: &ColumnRef, rt: u32, ncols: u32) -> Result<u32> {
    if c.levels_up != 0 || c.rt_index != rt {
        return Err(PgError::internal("unexpected column reference in a DML expression"));
    }
    row_slot(c, ncols)
}

/// Slot of a FROM/USING column: `from_base + k`, where `k` is the position of the column in the
/// flattened FROM output (`from_vars`, the planner's bind-time vars of the FROM plan).
fn from_slot(c: &ColumnRef, from_vars: &[BoundExpr], from_base: u32) -> Result<u32> {
    if c.levels_up != 0 {
        return Err(PgError::internal("unexpected outer column reference in a DML expression"));
    }
    match from_vars.iter().position(|v| matches!(&v.kind, ExprKind::Column(vc) if vc == c)) {
        Some(k) => Ok(from_base + k as u32),
        None => Err(PgError::internal("column reference not found in the DML input")),
    }
}

/// UPDATE/DELETE input row: `table row (ncols) ++ rowid ++ system columns of the target ++ FROM columns`;
/// `from_vars` names everything after the rowid.
pub(super) fn dml_input_slot(c: &ColumnRef, target_rt: u32, ncols: u32, from_vars: &[BoundExpr]) -> Result<u32> {
    if c.levels_up == 0 && c.rt_index == target_rt && c.attnum >= 0 {
        return row_slot(c, ncols);
    }
    from_slot(c, from_vars, ncols + 1)
}

/// UPDATE/DELETE RETURNING input row: `new/deleted table row (ncols) ++ what follows the rowid`.
pub(super) fn dml_returning_slot(c: &ColumnRef, target_rt: u32, ncols: u32, from_vars: &[BoundExpr], system: &[i16]) -> Result<u32> {
    if c.levels_up == 0 && c.rt_index == target_rt
        && let Some(k) = returned_system_slot(c.attnum, system) {
            return Ok(ncols + from_vars.len() as u32 + k);
        }
    if c.levels_up == 0 && c.rt_index == target_rt {
        return row_slot(c, ncols);
    }
    from_slot(c, from_vars, ncols)
}

/// Position of the system column `attnum` among those the executor appends to a row of the RETURNING
/// input: `tableoid`, then `ModifyTableNode::returning_system`.
pub(crate) fn returned_system_slot(attnum: i16, system: &[i16]) -> Option<u32> {
    if attnum == TABLEOID_ATTNUM {
        return Some(0);
    }
    system.iter().position(|a| *a == attnum).map(|k| k as u32 + 1)
}

/// The system columns a RETURNING list reads of the row versions `rows` (range table indexes).
pub(crate) fn returning_system(entries: &[TargetEntry], rows: &[u32]) -> Result<Vec<i16>> {
    let exprs: Vec<&BoundExpr> = entries.iter().map(|t| &t.expr).collect();
    let read = build::dml_extras(&[], &[], &exprs)?;
    let mut attrs: Vec<i16> = read.system.iter().filter(|(rt, _)| rows.contains(rt)).map(|(_, a)| *a).collect();
    attrs.sort_unstable();
    attrs.dedup();
    Ok(attrs)
}

/// `ModifyTableNode::returning_routed_system` for an INSERT into `target`, `rows` being the entries that name
/// the inserted row.
pub(crate) fn reads_routed_system(st: &PlannerState, target: Oid, entries: &[TargetEntry], rows: &[u32]) -> Result<bool> {
    Ok(st.ctx.env.snapshot().is_partitioned(target) && returning_system(entries, rows)?.iter().any(|a| *a <= -2))
}

/// INSERT ON CONFLICT: `existing row (ncols) ++ excluded row (ncols) ++ system` (of the existing row).
pub(super) fn conflict_slot(c: &ColumnRef, excluded_rt: u32, ncols: u32, system: &[i16]) -> Result<u32> {
    if c.levels_up != 0 {
        return Err(PgError::internal("unexpected outer column reference in ON CONFLICT"));
    }
    if c.rt_index == 1 && build::is_stored_system_column(c.attnum) {
        let k = system.iter().position(|a| *a == c.attnum);
        let k = k.ok_or_else(|| PgError::internal("system column not found in the ON CONFLICT input"))?;
        return Ok(2 * ncols + k as u32);
    }
    if c.rt_index == 1 {
        row_slot(c, ncols)
    } else if c.rt_index == excluded_rt {
        Ok(ncols + row_slot(c, ncols)?)
    } else {
        Err(PgError::internal("unexpected column reference in ON CONFLICT"))
    }
}

/// Rewrite every level-0 `Column` of `e` into `InputRef(map(column))`, bottom-up. Sub-plan
/// arguments are rewritten too (they are evaluated over the same input row).
pub(crate) fn remap_columns(e: BoundExpr, map: &dyn Fn(&ColumnRef) -> Result<u32>) -> Result<BoundExpr> {
    e.transform(&mut |x: BoundExpr| -> Result<BoundExpr> {
        let slot = match &x.kind {
            ExprKind::Column(c) => Some(map(c)?),
            _ => None,
        };
        match slot {
            Some(s) => Ok(BoundExpr::input_ref(s, x.ty)),
            None => Ok(x),
        }
    })
}

/// `SetToDefault` must have been replaced by the time an expression reaches the plan.
pub(crate) fn reject_default(e: &BoundExpr) -> Result<()> {
    if e.any(&mut |x: &BoundExpr| matches!(x.kind, ExprKind::SetToDefault { .. })) {
        return Err(PgError::new(FEATURE_NOT_SUPPORTED, "DEFAULT is not allowed in this context"));
    }
    Ok(())
}

/// The value a column gets when the statement says DEFAULT (or supplies nothing): the column's default
/// expression (over no input row) or NULL.
pub(crate) fn default_expr(st: &mut PlannerState, target: &TargetTable, attnum: i16) -> Result<BoundExpr> {
    let col = column_of(target, attnum)?;
    match &col.default {
        Some(d) => {
            if d.any(&mut |x: &BoundExpr| matches!(x.kind, ExprKind::Column(_))) {
                return Err(PgError::internal("column default references a column"));
            }
            note_expr_deps(st, d);
            Ok(d.clone())
        }
        None => {
            let null = BoundExpr::null(col.ty);
            // rewriteHandler.c `build_column_default`: a domain-typed column without a default gets
            // `coerce_to_domain(NULL)`, so the domain's NOT NULL / CHECK constraints still apply.
            let is_domain =
                pgarbor_types::TypeEnv::type_info(st.ctx.env, col.ty.oid).is_some_and(|t| t.typtype == b'd');
            if !is_domain {
                return Ok(null);
            }
            Ok(BoundExpr::new(
                ExprKind::CoerceToDomain(Box::new(pgarbor_sql::ir::CoerceToDomain {
                    arg: null,
                    domain: col.ty.oid,
                    form: pgarbor_sql::ir::CoercionForm::Implicit,
                    pos: None,
                })),
                col.ty,
            ))
        }
    }
}

/// Lower one value of a DML statement for column `attnum`: DEFAULT becomes the column default, then
/// constant folding and sub-link planning. Column references are still bind-time (remapped later).
pub(crate) fn lower_value(st: &mut PlannerState, e: BoundExpr, target: &TargetTable, attnum: i16) -> Result<BoundExpr> {
    let e = if matches!(e.kind, ExprKind::SetToDefault { .. }) { default_expr(st, target, attnum)? } else { e };
    let e = simplify::simplify_expr(st, e)?;
    let e = subplan::process_sublinks(st, e)?;
    reject_default(&e)?;
    Ok(e)
}

/// `(attnum, is_default)` for every target column an assignment sets (PG `SetToDefault` detection).
fn assignment_defaults(a: &Assignment) -> Vec<(i16, bool)> {
    let is_default = |e: &BoundExpr| matches!(e.kind, ExprKind::SetToDefault { .. });
    if let [only] = a.targets.as_slice() {
        return vec![(only.attnum, is_default(&a.value))];
    }
    match &a.value.kind {
        ExprKind::Row(row) => a.targets.iter().zip(row.args.iter()).map(|(t, e)| (t.attnum, is_default(e))).collect(),
        _ => a.targets.iter().map(|t| (t.attnum, false)).collect(),
    }
}

/// PG `rewriteTargetListIU` for UPDATE and ON CONFLICT DO UPDATE: identity GENERATED ALWAYS and generated
/// columns can only be assigned DEFAULT. Checked in column order, like PG.
pub(crate) fn check_update_targets(target: &TargetTable, assigns: &[Assignment]) -> Result<()> {
    let mut assigned: Vec<(i16, bool)> = Vec::new();
    for a in assigns {
        assigned.extend(assignment_defaults(a));
    }
    for col in target.columns.iter() {
        let non_default = assigned.iter().any(|(n, d)| *n == col.attnum && !*d);
        if !non_default {
            continue;
        }
        if matches!(col.identity, Some(IdentityKind::Always)) {
            return Err(PgError::new(
                GENERATED_ALWAYS,
                format!("column \"{}\" can only be updated to DEFAULT", col.name),
            )
            .with_detail(format!("Column \"{}\" is an identity column defined as GENERATED ALWAYS.", col.name)));
        }
        if col.generated.is_some() {
            return Err(PgError::new(
                GENERATED_ALWAYS,
                format!("column \"{}\" can only be updated to DEFAULT", col.name),
            )
            .with_detail(format!("Column \"{}\" is a generated column.", col.name)));
        }
    }
    Ok(())
}

/// PG `rewriteTargetListIU` for INSERT ... SELECT: identity GENERATED ALWAYS (unless OVERRIDING) and
/// generated columns cannot receive a non-DEFAULT value. VALUES sources are checked by the binder.
pub(super) fn check_query_insert(target: &TargetTable, columns: &[i16], overriding: Option<Overriding>) -> Result<()> {
    for col in target.columns.iter() {
        if col.dropped || !columns.contains(&col.attnum) {
            continue;
        }
        if matches!(col.identity, Some(IdentityKind::Always))
            && overriding != Some(Overriding::System)
            && overriding != Some(Overriding::User)
        {
            return Err(PgError::new(
                GENERATED_ALWAYS,
                format!("cannot insert a non-DEFAULT value into column \"{}\"", col.name),
            )
            .with_detail(format!(
                "Column \"{}\" is an identity column defined as GENERATED ALWAYS.",
                col.name
            ))
            .with_hint("Use OVERRIDING SYSTEM VALUE to override."));
        }
        if col.generated.is_some() {
            return Err(PgError::new(
                GENERATED_ALWAYS,
                format!("cannot insert a non-DEFAULT value into column \"{}\"", col.name),
            )
            .with_detail(format!("Column \"{}\" is a generated column.", col.name)));
        }
    }
    Ok(())
}

/// Lower one assignment into `(attnum, value)` pairs (values still bind-time). A multi-column SET takes
/// a row constructor (one value per column) or a row sub-link (one field selection per column).
pub(crate) fn lower_assignment(st: &mut PlannerState, target: &TargetTable, a: &Assignment) -> Result<Vec<(i16, BoundExpr)>> {
    if row_source(a).is_some() {
        // One sub-plan evaluates the row; each target column selects its field from that row.
        let whole = plan_row_source(st, a)?;
        return assign_fields(st, target, a, &whole);
    }
    if let [only] = a.targets.as_slice() {
        let v = lower_value(st, a.value.clone(), target, only.attnum)?;
        return Ok(vec![(only.attnum, v)]);
    }
    match &a.value.kind {
        ExprKind::Row(row) => {
            if row.args.len() != a.targets.len() {
                return Err(PgError::new(SYNTAX_ERROR, "number of columns does not match number of values"));
            }
            let mut out = Vec::with_capacity(a.targets.len());
            for (t, arg) in a.targets.iter().zip(row.args.iter()) {
                let v = lower_value(st, arg.clone(), target, t.attnum)?;
                out.push((t.attnum, v));
            }
            Ok(out)
        }
        _ => Err(PgError::internal("multi-column assignment value is neither a row nor a sub-link")),
    }
}

/// The sub-select of `(a, b) = (SELECT ..)` (PG `MULTIEXPR_SUBLINK`); `None` for any other assignment.
pub(crate) fn row_source(a: &Assignment) -> Option<&SubLink> {
    row_sublink(a).map(|(_, link)| link)
}

/// The row sub-link of an assignment: its whole value, or the one that the new column values of
/// `(a[1], b) = (SELECT ..)` select their fields from.
fn row_sublink(a: &Assignment) -> Option<(BoundExpr, &SubLink)> {
    fn find(e: &BoundExpr) -> Option<(&BoundExpr, &SubLink)> {
        match &e.kind {
            ExprKind::SubLink(link) if link.kind == SubLinkKind::Row => Some((e, link)),
            ExprKind::Row(row) => row.args.iter().find_map(find),
            ExprKind::FieldSelect(sel) => find(&sel.arg),
            ExprKind::FieldAssign(f) => find(&f.value).or_else(|| find(&f.container)),
            ExprKind::SubscriptAssign(s) => find(&s.value).or_else(|| find(&s.container)),
            _ => None,
        }
    }
    find(&a.value).map(|(e, link)| (e.clone(), link))
}

/// Plan the sub-select of [`row_source`].
pub(crate) fn plan_row_source(st: &mut PlannerState, a: &Assignment) -> Result<BoundExpr> {
    let source = row_sublink(a).map(|(e, _)| e).ok_or_else(|| PgError::internal("assignment without a row sub-select"))?;
    let whole = simplify::simplify_expr(st, source)?;
    let whole = subplan::process_sublinks(st, whole)?;
    reject_default(&whole)?;
    Ok(whole)
}

/// Each target column of `a` takes its field of the planned row `whole`.
pub(crate) fn assign_fields(st: &mut PlannerState, target: &TargetTable, a: &Assignment, whole: &BoundExpr) -> Result<Vec<(i16, BoundExpr)>> {
    if matches!(a.value.kind, ExprKind::SubLink(_)) {
        let field = |(t, field): (&AssignTarget, i16)| {
            let sel = FieldSelect { arg: whole.clone(), field, field_name: t.name.clone() };
            (t.attnum, BoundExpr::new(ExprKind::FieldSelect(Box::new(sel)), t.ty))
        };
        return Ok(a.targets.iter().zip(1i16..).map(field).collect());
    }
    // New column values that select from the sub-select themselves: the planned row takes its place.
    let values: &[BoundExpr] = match &a.value.kind {
        ExprKind::Row(row) if a.targets.len() > 1 => &row.args,
        _ => std::slice::from_ref(&a.value),
    };
    let mut out = Vec::with_capacity(a.targets.len());
    for (t, value) in a.targets.iter().zip(values) {
        let held = value.clone().transform(&mut |x: BoundExpr| -> Result<BoundExpr> {
            match &x.kind {
                ExprKind::SubLink(link) if link.kind == SubLinkKind::Row => Ok(BoundExpr::new(ExprKind::InputRef(u32::MAX), x.ty)),
                _ => Ok(x),
            }
        })?;
        let lowered = lower_value(st, held, target, t.attnum)?;
        let placed = lowered.transform(&mut |x: BoundExpr| -> Result<BoundExpr> {
            match x.kind {
                ExprKind::InputRef(u32::MAX) => Ok(whole.clone()),
                _ => Ok(x),
            }
        })?;
        out.push((t.attnum, placed));
    }
    Ok(out)
}

/// Rewrite the stored generated columns of the target as expressions over the NEW row (`InputRef(attnum-1)`).
pub(crate) fn generated_exprs(st: &mut PlannerState, target: &TargetTable) -> Result<Vec<(i16, BoundExpr)>> {
    let ncols = target.columns.len() as u32;
    let mut out = Vec::new();
    for col in target.columns.iter() {
        if col.dropped {
            continue;
        }
        if let Some((GeneratedKind::Stored, expr)) = &col.generated {
            let e = simplify::simplify_expr(st, expr.clone())?;
            note_expr_deps(st, &e);
            // `tableoid` in a generation expression is the target relation's OID (PG stores the OID of
            // the table the row is written to); it is not a column of the row being computed.
            let target_oid = target.oid;
            let e = e.transform(&mut |x: BoundExpr| -> Result<BoundExpr> {
                let is_tableoid = matches!(&x.kind, ExprKind::Column(c)
                    if c.levels_up == 0 && c.rt_index == 1 && c.attnum == TABLEOID_ATTNUM);
                if is_tableoid {
                    return Ok(BoundExpr::new(ExprKind::Const(Datum::Oid(target_oid)), TypeId::OID));
                }
                Ok(x)
            })?;
            let e = remap_columns(e, &|c: &ColumnRef| target_slot(c, 1, ncols))?;
            out.push((col.attnum, e));
        }
    }
    Ok(out)
}

/// Whole-row and `tableoid` references of an expression over the new row, spelled out.
fn target_row(e: BoundExpr, target: &TargetTable) -> Result<BoundExpr> {
    spell_out_row(e, target.oid, target.columns.iter().map(|c| (c.name.as_str(), c.ty, c.dropped)))
}

/// CHECK constraints over the NEW row (`InputRef(attnum-1)`).
pub(crate) fn target_checks(target: &TargetTable) -> Result<Vec<(Oid, String, BoundExpr)>> {
    let ncols = target.columns.len() as u32;
    let mut out = Vec::with_capacity(target.checks.len());
    for c in target.checks.iter() {
        let e = target_row(c.expr.clone(), target)?;
        let e = remap_columns(e, &|cr: &ColumnRef| target_slot(cr, 1, ncols))?;
        out.push((c.constraint, c.name.clone(), e));
    }
    Ok(out)
}

/// The new row is checked before it has a place: its `ctid` is (InvalidBlockNumber,0).
fn unstored_ctid(mut e: BoundExpr) -> Result<BoundExpr> {
    pgarbor_sql::binder::rule_walk::walk_expr(&mut e, 0, &mut |x, depth| {
        if matches!(&x.kind, ExprKind::Column(c) if c.levels_up == depth && c.rt_index == 1 && c.attnum == CTID_ATTNUM) {
            *x = BoundExpr::constant(pgarbor_types::Datum::Int8(i64::from(u32::MAX) << 16), TypeId::TID);
        }
        Ok(false)
    })?;
    Ok(e)
}

/// The system columns a check option reads, which follow the row's columns (see `WCO_SYSTEM_COLUMNS`).
/// `tableoid` is that of the relation that holds the row, which may be a partition or a child of the
/// target. The others are there for a stored row only.
fn wco_system_columns(e: BoundExpr, ncols: u32, stored: bool) -> Result<BoundExpr> {
    e.transform(&mut |x: BoundExpr| -> Result<BoundExpr> {
        let ExprKind::Column(c) = &x.kind else { return Ok(x) };
        let system = c.levels_up == 0 && c.rt_index == 1 && c.attnum < 0;
        let k = u32::from(c.attnum.unsigned_abs()).wrapping_sub(1);
        if system && k < WCO_SYSTEM_COLUMNS && (stored || c.attnum == TABLEOID_ATTNUM) {
            return Ok(BoundExpr::new(ExprKind::InputRef(ncols + k), x.ty));
        }
        Ok(x)
    })
}

/// WITH CHECK OPTIONs over the NEW row (`InputRef(attnum-1)`) and its system columns, sub-links planned.
pub(crate) fn target_wco(st: &mut PlannerState, target: &TargetTable) -> Result<Vec<pgarbor_sql::ir::TargetWco>> {
    let ncols = target.columns.len() as u32;
    let mut out = Vec::with_capacity(target.wco.len());
    for w in target.wco.iter() {
        // A conflicting row is stored already, and a view's check option runs after the write: both read
        // the system columns of the row. The policies check a new row before it is stored.
        let stored = matches!(w.kind, WcoKind::ViewCheck | WcoKind::ViewConflict | WcoKind::RlsConflict);
        let e = if stored { w.expr.clone() } else { unstored_ctid(w.expr.clone())? };
        let e = simplify::simplify_expr(st, e)?;
        let e = target_row(wco_system_columns(subplan::process_sublinks(st, e)?, ncols, stored)?, target)?;
        let e = remap_columns(e, &|cr: &ColumnRef| target_slot(cr, 1, ncols))?;
        out.push(pgarbor_sql::ir::TargetWco { kind: w.kind, relname: w.relname.clone(), polname: w.polname.clone(), expr: e });
    }
    Ok(out)
}

/// Slot of a reference to the `old` or `new` row, which follow the `base` columns of the RETURNING input
/// (see `ModifyTableNode::returning_versions`); `None` for any other reference.
pub(super) fn version_slot(c: &ColumnRef, old_rt: u32, new_rt: u32, base: u32, ncols: u32, system: &[i16]) -> Option<Result<u32>> {
    let start = match c.rt_index {
        _ if c.levels_up != 0 => return None,
        rt if rt == old_rt => base,
        rt if rt == new_rt => base + ncols + 1 + system.len() as u32,
        _ => return None,
    };
    Some(match returned_system_slot(c.attnum, system) {
        Some(k) => Ok(start + ncols + k),
        None => row_slot(c, ncols).map(|slot| start + slot),
    })
}

/// Where the whole rows that a data-modifying statement reads come from.
pub(crate) struct WholeRows<'a> {
    pub target: &'a TargetTable,
    /// The range table indexes of the target and its row versions, and whether the row may be missing.
    pub versions: &'a [(u32, bool)],
    /// The bind-time vars of the FROM items, with their `tableoid` where a row may be missing.
    pub input: &'a [BoundExpr],
}

impl WholeRows<'_> {
    /// `e` with whole-row references spelled out as row constructors, which are NULL for a missing row.
    pub(crate) fn spell_out(&self, e: BoundExpr) -> Result<BoundExpr> {
        e.transform(&mut |x: BoundExpr| {
            Ok(match &x.kind {
                ExprKind::Column(c) if c.levels_up == 0 && c.attnum == 0 => self.row(c.rt_index, x.ty).unwrap_or(x),
                _ => x,
            })
        })
    }

    fn row(&self, rt: u32, ty: TypeId) -> Option<BoundExpr> {
        let (args, names, identity): (Vec<BoundExpr>, Vec<String>, _);
        match self.versions.iter().find(|(version, _)| *version == rt) {
            Some((_, may_be_missing)) => {
                let columns = &self.target.columns;
                args = columns.iter().map(|c| row_field(rt, c.attnum, c.ty, c.dropped)).collect();
                names = columns.iter().map(|c| c.name.clone()).collect();
                identity = may_be_missing.then(|| BoundExpr::column(0, rt, TABLEOID_ATTNUM, TypeId::OID));
            }
            None => {
                let attr = |v: &BoundExpr| match &v.kind {
                    ExprKind::Column(c) if c.levels_up == 0 && c.rt_index == rt => Some(c.attnum),
                    _ => None,
                };
                let mut fields: Vec<(i16, TypeId)> =
                    self.input.iter().filter_map(|v| attr(v).filter(|n| *n > 0).map(|n| (n, v.ty))).collect();
                fields.sort_unstable_by_key(|(attnum, _)| *attnum);
                fields.dedup_by_key(|(attnum, _)| *attnum);
                identity = self.input.iter().find(|v| attr(v) == Some(TABLEOID_ATTNUM)).cloned();
                if fields.is_empty() && identity.is_none() {
                    return None;
                }
                args = fields.iter().map(|(attnum, ty)| row_field(rt, *attnum, *ty, ty.oid == 0)).collect();
                names = (1..=args.len()).map(|i| format!("f{i}")).collect();
            }
        }
        let row = BoundExpr::new(ExprKind::Row(Box::new(RowExpr { args, names, explicit_cast: false, join_alias: None, version: None })), ty);
        let Some(arg) = identity else { return Some(row) };
        let missing = NullTest { arg, is_null: true, row_semantics: false };
        let cond = BoundExpr::new(ExprKind::NullTest(Box::new(missing)), TypeId::BOOL);
        let arms = vec![CaseArm { cond, result: BoundExpr::null(ty) }];
        Some(BoundExpr::new(ExprKind::Case(Box::new(CaseExpr { arg: None, arms, default: Some(Box::new(row)) })), ty))
    }
}

fn row_field(rt: u32, attnum: i16, ty: TypeId, dropped: bool) -> BoundExpr {
    if dropped { BoundExpr::null(TypeId::TEXT) } else { BoundExpr::column(0, rt, attnum, ty) }
}

/// Lower a RETURNING list: simplify, plan sub-links, spell out `rows`, map columns with `map`. Returns the expressions and
/// the RowDescription-style output slots.
pub(crate) fn lower_returning(
    st: &mut PlannerState,
    entries: &[TargetEntry],
    rows: &WholeRows<'_>,
    map: &dyn Fn(&ColumnRef) -> Result<u32>,
) -> Result<(Vec<BoundExpr>, Vec<OutCol>)> {
    let mut exprs = Vec::with_capacity(entries.len());
    let mut out = Vec::with_capacity(entries.len());
    for t in entries {
        let e = simplify::simplify_expr(st, t.expr.clone())?;
        let e = subplan::process_sublinks(st, e)?;
        reject_default(&e)?;
        let e = remap_columns(rows.spell_out(e)?, map)?;
        out.push(OutCol { name: t.name.clone(), ty: e.ty });
        exprs.push(e);
    }
    Ok((exprs, out))
}

/// The system columns of the target among `vars`, the input slots from `first` on.
pub(crate) fn target_system(vars: &[BoundExpr], first: u32, target_rt: u32) -> Vec<(u32, i16)> {
    let of_target = (first..).zip(vars).filter_map(|(slot, v)| match &v.kind {
        ExprKind::Column(c) if c.rt_index == target_rt && build::is_stored_system_column(c.attnum) => Some((slot, c.attnum)),
        _ => None,
    });
    of_target.collect()
}
