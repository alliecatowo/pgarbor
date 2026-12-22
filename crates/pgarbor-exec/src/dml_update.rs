//! UPDATE row processing (lease EXE-28, sonnet, north-star). PG: `nodeModifyTable.c`
//! (`ExecUpdate`, `ExecUpdateAct`, EvalPlanQual), `execIndexing.c`. Spec: plan.rs `UpdateSpec`.
//!
//! ## Input and identity
//! The ModifyTable input row is `table row (ncols) ++ rowid ++ extra FROM columns`;
//! `rowid = input[rowid_slot]` (a `ctid`, `tid::to_rowid`). The first `ncols` slots are the old row image as
//! seen by the statement snapshot.
//!
//! ## `update_one` (one input row)
//! 1. `rowstore::lock_row(ex, td, rowid, ForNoKeyUpdate, Block)` (use `ForUpdate` if any assigned
//!    column is a key of a unique index or referenced by a foreign key). Outcomes:
//!    * `Gone` -> skip the row (concurrently deleted); returns `None`.
//!    * `Current(img)` -> old image `img`.
//!    * `Changed(latest)` (READ COMMITTED) -> EvalPlanQual per [`EpqPolicy`]: if `policy.quals` is `None`
//!      (joins / FROM) return the 40001 error `could not serialize access due to concurrent update`;
//!      else evaluate every qual over `latest` (`eval::eval_qual`); any false -> skip the row (`None`);
//!      otherwise rebuild the input row as `latest ++ rowid ++ <extra columns unchanged>` and continue
//!      with `latest` as the old image (assignments are re-evaluated against it).
//! 2. [`build_new_row`]: evaluate the assignments over the input row; apply to a copy of the old image;
//!    `SetToDefault{attnum}` that survives in an assignment expression is replaced by the evaluated
//!    column default (`ModifyTarget.meta.columns[attnum-1].default`, NULL if none); then
//!    [`recompute_generated`] for `spec.generated`.
//! 3. If the new row is identical to the old row (all slots `not_distinct`) the row is STILL counted and
//!    written (PG writes a new tuple version); skipping index maintenance is allowed.
//! 4. [`apply_update`]: `constraints::enforce` -> `rowstore::write_row` (same rowid) ->
//!    `index_maint::update_entries(.., modified_cols)` -> `after::queue_row_events`. Returns the new image.
//! A target row matched by SEVERAL input rows is updated once (first match): the caller
//! (`modify`) dedups by rowid before calling.
use pgarbor_sql::ir::WcoKind;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_core::locks::LockMode;
use pgarbor_core::WaitPolicy;
use pgarbor_plan::plan::{ModifyTarget, UpdateSpec};
use pgarbor_sql::ir::{BoundExpr, ExprKind};
use pgarbor_types::Datum;

use crate::constraints;
use crate::error;
use crate::eval;
use crate::after;
use crate::index_maint;
use crate::rowstore::{self, RowLock};
use crate::context::ExecContext;
use crate::runtime::Executor;
use crate::tabledesc::TableDesc;

/// How to handle a concurrently changed row under READ COMMITTED (EvalPlanQual lite).
// CONTRACT
#[derive(Clone, Debug, Default)]
pub struct EpqPolicy {
    /// Qualifications to re-check against the latest row version (expressions over a TABLE row,
    /// `InputRef(attnum-1)`); `None` = EPQ unsupported for this plan shape (joins): 40001.
    pub quals: Option<Vec<BoundExpr>>,
    /// The writer is a MERGE, which names its change differently in 27000 errors.
    pub merge: bool,
    /// Input slots of the target's system columns, with their `attnum`.
    pub system: Vec<(u32, i16)>,
}

/// The row-lock mode an UPDATE of `spec` takes on its target row: `ForUpdate` when a BEFORE ROW trigger
/// or a key column is involved, else `ForNoKeyUpdate`.
pub fn update_lock_mode(ex: &Executor, td: &TableDesc, spec: &UpdateSpec) -> LockMode {
    let event = pgarbor_catalog::model::object::TriggerEvent::Update;
    let assigned = assigned_attnums(spec);
    if crate::triggers::has_row_before(ex.cx, td.oid, event) || touches_key(td, &assigned) {
        LockMode::ForUpdate
    } else {
        LockMode::ForNoKeyUpdate
    }
}

pub fn update_one(
    ex: &mut Executor,
    td: &TableDesc,
    target: &ModifyTarget,
    spec: &UpdateSpec,
    policy: &EpqPolicy,
    input: &[Datum],
    rowid: u64,
) -> Result<Option<(Vec<Datum>, Vec<Datum>)>> {
    let n = td.ncols();
    let mode = update_lock_mode(ex, td, spec);

    let change = if policy.merge { "updated or deleted" } else { "updated" };
    // PG `GetTupleForTrigger` always says "updated".
    let has_trigger = crate::triggers::has_row_before(ex.cx, td.oid, pgarbor_catalog::model::object::TriggerEvent::Update);
    rowstore::check_not_self_modified(ex, td.oid, rowid, if has_trigger { "updated" } else { change })?;

    // `eval_input` is `Some` only when EvalPlanQual rebuilt the input row from the latest image.
    let (old_row, eval_input): (Vec<Datum>, Option<Vec<Datum>>) =
        match rowstore::lock_row(ex, td, rowid, mode, WaitPolicy::Block)
            .map_err(|e| rowstore::wait_context(e, td, rowid, "updating"))?
        {
            RowLock::Gone => return Ok(None),
            RowLock::Current(img) => (img, None),
            RowLock::NotAvailable => return Err(error::row_lock_not_available(&td.name)),
            RowLock::Changed(latest) => {
                let quals = match &policy.quals {
                    Some(q) => q,
                    None => return Err(serialization_failure()),
                };
                if latest.len() != n {
                    return Err(PgError::internal(format!(
                        "latest image of row {rowid} has {} values, table {} has {n} attributes",
                        latest.len(),
                        td.name
                    )));
                }
                rowstore::mark_locked(ex, td.oid, rowid, mode)?;
                let rebuilt = latest_input(ex, td, &policy.system, &latest, input, rowid)?;
                for q in quals.iter() {
                    if !eval::eval_qual(ex, q, &rebuilt)? {
                        return Ok(None);
                    }
                }
                (latest, Some(rebuilt))
            }
        };

    let eval_row: &[Datum] = match &eval_input {
        Some(v) => v.as_slice(),
        None => input,
    };
    update_locked(ex, td, target, spec, eval_row, rowid, old_row, change)
}

/// The input row over again for the version `latest` of its target row: that image, then the input's
/// rowid, system columns (`system`) and extra FROM slots.
pub(crate) fn latest_input(
    ex: &Executor,
    td: &TableDesc,
    system: &[(u32, i16)],
    latest: &[Datum],
    input: &[Datum],
    rowid: u64,
) -> Result<Vec<Datum>> {
    let mut row = latest.to_vec();
    row.extend_from_slice(input.get(td.ncols()..).unwrap_or_default());
    ex.refresh_system_columns(&mut row, td.oid, rowid, system)?;
    Ok(row)
}

/// UPDATE of a row this statement has already locked: `old_row` is its current image. Evaluates the
/// assignments over `input`, runs BEFORE ROW triggers, and stores the new version. Returns
/// `(old image, stored new image)`, or `None` when a BEFORE ROW trigger skipped the row.
/// `change`: see [`store_update`].
#[allow(clippy::too_many_arguments)]
pub fn update_locked(
    ex: &mut Executor,
    td: &TableDesc,
    target: &ModifyTarget,
    spec: &UpdateSpec,
    input: &[Datum],
    rowid: u64,
    old_row: Vec<Datum>,
    change: &str,
) -> Result<Option<(Vec<Datum>, Vec<Datum>)>> {
    let assigned = assigned_attnums(spec);
    let event = pgarbor_catalog::model::object::TriggerEvent::Update;
    let has_trigger = crate::triggers::has_row_before(ex.cx, td.oid, event);
    let new_row = build_new_row(ex, td, target, spec, &old_row, input)?;
    let updated = trigger_columns(ex.cx, td.oid, spec);
    let Some(new_row) = crate::triggers::before_row(ex.cx, td, event, Some(&old_row), new_row, &updated)? else {
        return Ok(None);
    };
    let modified = if has_trigger { None } else { Some(assigned.as_slice()) };
    let stored = store_update(ex, td, rowid, &old_row, new_row, modified, &updated, change)?;
    Ok(Some((old_row, stored)))
}

pub fn build_new_row(
    ex: &mut Executor,
    td: &TableDesc,
    target: &ModifyTarget,
    spec: &UpdateSpec,
    old_row: &[Datum],
    input: &[Datum],
) -> Result<Vec<Datum>> {
    let n = td.ncols();
    if old_row.len() != n {
        return Err(PgError::internal(format!(
            "UPDATE old row has {} values, table {} has {n} attributes",
            old_row.len(),
            td.name
        )));
    }
    let mut row: Vec<Datum> = old_row.to_vec();
    // Every assignment is evaluated over the INPUT row (the old values), so order does not matter.
    for (attnum, expr) in spec.assignments.iter() {
        let idx = slot(*attnum, n)?;
        if td.cols[idx].dropped {
            return Err(PgError::internal(format!("UPDATE assigns dropped attribute {attnum}")));
        }
        let value = assignment_value(ex, target, expr, input)?;
        row[idx] = value;
    }
    recompute_generated(ex, &spec.generated, &mut row)?;
    Ok(row)
}

/// Recompute stored generated columns `(attnum, expr)` over the (new) row, in order.
pub fn recompute_generated(ex: &mut Executor, generated: &[(i16, BoundExpr)], row: &mut Vec<Datum>) -> Result<()> {
    for (attnum, expr) in generated.iter() {
        let idx = slot(*attnum, row.len())?;
        let value = eval::eval(ex, expr, row.as_slice())?;
        row[idx] = value;
    }
    Ok(())
}

/// Low-level in-place update used by ON CONFLICT DO UPDATE and foreign-key actions (`None`: a BEFORE
/// trigger skipped the row) (module
/// docs step 4). `modified_cols`: assigned attnums when known (index maintenance hint).
///
/// Row counting is NOT done here: the ModifyTable driver counts top-level rows only (PG does not count
/// cascaded or conflict-action changes in the command's row count for FK actions).
pub fn apply_update(
    ex: &mut Executor,
    td: &TableDesc,
    rowid: u64,
    old_row: &[Datum],
    new_row: Vec<Datum>,
    modified_cols: Option<&[i16]>,
) -> Result<Option<Vec<Datum>>> {
    let event = pgarbor_catalog::model::object::TriggerEvent::Update;
    let has_trigger = crate::triggers::has_row_before(ex.cx, td.oid, event);
    let updated = updated_columns(modified_cols.unwrap_or_default(), &td.stored_generated, has_trigger);
    let Some(new_row) = crate::triggers::before_row(ex.cx, td, event, Some(old_row), new_row, &updated)? else {
        return Ok(None);
    };
    let mut new_row = new_row;
    // A foreign-key action changes columns that generated ones may be computed from.
    if !has_trigger {
        crate::triggers::recompute_stored(ex.cx, td, &mut new_row)?;
    }
    let generated = td.cols.iter().filter(|c| c.generated.is_some()).map(|c| c.attnum);
    let with_generated: Option<Vec<i16>> = modified_cols.map(|cols| cols.iter().copied().chain(generated).collect());
    // A trigger may have changed any column.
    let hint = if has_trigger { None } else { with_generated.as_deref() };
    store_update(ex, td, rowid, old_row, new_row, hint, &updated, "updated").map(Some)
}

/// Check and store the new row. `change` names the running command's change in the error for a row its
/// BEFORE triggers or expressions already wrote ([`rowstore::check_not_self_modified`]).
#[allow(clippy::too_many_arguments)]
pub(crate) fn store_update(
    ex: &mut Executor,
    td: &TableDesc,
    rowid: u64,
    old_row: &[Datum],
    new_row: Vec<Datum>,
    modified_cols: Option<&[i16]>,
    updated: &[i16],
    change: &str,
) -> Result<Vec<Datum>> {
    // A partition's new row must stay inside its bound (PG `ExecUpdateAct`: before the constraints).
    if crate::partition::is_partition(&*ex.cx, td.oid)? && !crate::partition::check_partition_constraint(ex, td, &new_row)? {
        return Err(crate::partition::partition_constraint_error(ex, td, &new_row));
    }
    constraints::enforce(ex, td, &new_row, WcoKind::RlsUpdate)?;
    rowstore::check_not_self_modified(ex, td.oid, rowid, change)?;
    rowstore::write_row(ex, td, rowid, &new_row)?;
    let rechecks = index_maint::update_entries(ex, td, rowid, old_row, &new_row, modified_cols)?;
    crate::heap_space::updated(ex, td, rowid, old_row, &new_row)?;
    after::queue_row_events(ex, td, rowid, Some(old_row), Some(&new_row), &rechecks, updated)?;
    Ok(new_row)
}

/// 40001 for an EvalPlanQual situation that cannot be re-checked (joins / FROM sources).
fn serialization_failure() -> PgError {
    PgError::new(SqlState::SERIALIZATION_FAILURE, "could not serialize access due to concurrent update")
}

/// The columns `UPDATE OF` triggers are matched against: the assigned ones plus the stored generated
/// columns the UPDATE recomputes (PG `ExecGetAllUpdatedCols`). Those are the ones computed from an
/// assigned column, or all of them when the table has a BEFORE UPDATE row trigger (`before_row`),
/// which may change any column (PG `ExecInitGenerated`).
pub(crate) fn updated_columns(assigned: &[i16], generated: &[(i16, BoundExpr)], before_row: bool) -> Vec<i16> {
    let mut out = assigned.to_vec();
    for (attnum, expr) in generated.iter() {
        let depends = before_row
            || expr.any(&mut |e: &BoundExpr| {
                matches!(&e.kind, ExprKind::InputRef(i) if assigned.iter().any(|a| i64::from(*a) == i64::from(*i) + 1))
            });
        if depends && !out.contains(attnum) {
            out.push(*attnum);
        }
    }
    out
}

/// [`updated_columns`] of an UPDATE of `relation`.
pub(crate) fn trigger_columns(cx: &ExecContext, relation: Oid, spec: &UpdateSpec) -> Vec<i16> {
    let event = pgarbor_catalog::model::object::TriggerEvent::Update;
    let assigned: Vec<i16> = spec.assignments.iter().map(|(attnum, _)| *attnum).collect();
    updated_columns(&assigned, &spec.generated, crate::triggers::has_row_before(cx, relation, event))
}

/// Attnums written by the UPDATE: assignments plus stored generated columns (recomputed).
fn assigned_attnums(spec: &UpdateSpec) -> Vec<i16> {
    let mut out: Vec<i16> = Vec::with_capacity(spec.assignments.len() + spec.generated.len());
    out.extend(spec.assignments.iter().map(|(a, _)| *a));
    out.extend(spec.generated.iter().map(|(a, _)| *a));
    out
}

/// True when the UPDATE may change a key: a column of a unique index (expression keys are treated
/// conservatively as keys) or a column referenced by a foreign key. Such updates take `FOR UPDATE`
/// instead of `FOR NO KEY UPDATE` (PG `ExecUpdate`, `RelationGetIndexAttrBitmap`).
fn touches_key(td: &TableDesc, assigned: &[i16]) -> bool {
    let unique_key_hit = td.unique_indexes().any(|idx| {
        idx.keys.iter().any(|k| k.expr.is_some() || k.column.map_or(false, |c| assigned.contains(&c)))
    });
    if unique_key_hit {
        return true;
    }
    td.fks_in.iter().any(|f| f.ref_cols.iter().any(|c| assigned.contains(c)))
}

/// Map a 1-based attnum to a slot of a row with `n` slots.
fn slot(attnum: i16, n: usize) -> Result<usize> {
    if attnum < 1 || attnum as usize > n {
        return Err(PgError::internal(format!("attribute number {attnum} out of range for {n} attributes")));
    }
    Ok(attnum as usize - 1)
}

/// Value of one SET expression over the input row. A `DEFAULT` (`SetToDefault`) that survived planning
/// is replaced by the column default, evaluated once per row (PG evaluates defaults per row).
fn assignment_value(ex: &mut Executor, target: &ModifyTarget, expr: &BoundExpr, input: &[Datum]) -> Result<Datum> {
    let has_default = expr.any(&mut |e: &BoundExpr| matches!(e.kind, ExprKind::SetToDefault { .. }));
    if has_default {
        let resolved = expr.clone().transform(&mut |e: BoundExpr| -> Result<BoundExpr> {
            let default_attnum = if let ExprKind::SetToDefault { attnum } = e.kind { Some(attnum) } else { None };
            match default_attnum {
                Some(attnum) => {
                    let value = column_default(ex, target, attnum)?;
                    Ok(BoundExpr::constant(value, e.ty))
                }
                None => Ok(e),
            }
        })?;
        return eval::eval(ex, &resolved, input);
    }
    eval::eval(ex, expr, input)
}

/// Evaluated column default of `attnum` (NULL when the column has none). Defaults are already coerced
/// to the column type when the DDL stores them.
fn column_default(ex: &mut Executor, target: &ModifyTarget, attnum: i16) -> Result<Datum> {
    let col = target
        .meta
        .column(attnum)
        .ok_or_else(|| PgError::internal(format!("DEFAULT refers to unknown attribute {attnum}")))?;
    match &col.default {
        None => Ok(Datum::Null),
        Some(d) => {
            let empty: &[Datum] = &[];
            eval::eval(ex, d, empty)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pgarbor_types::TypeId;

    #[test]
    fn slot_maps_attnum_to_index() {
        assert_eq!(slot(1, 3).unwrap(), 0);
        assert_eq!(slot(3, 3).unwrap(), 2);
    }

    #[test]
    fn slot_rejects_out_of_range_attnums() {
        assert!(slot(0, 3).is_err());
        assert!(slot(-1, 3).is_err());
        assert!(slot(4, 3).is_err());
    }

    #[test]
    fn updated_columns_follow_generated_dependencies() {
        let generated = vec![
            (3, BoundExpr::input_ref(0, TypeId::INT4)),
            (4, BoundExpr::input_ref(1, TypeId::INT4)),
        ];
        assert_eq!(updated_columns(&[2], &generated, false), vec![2, 4]);
        assert_eq!(updated_columns(&[2], &generated, true), vec![2, 3, 4]);
    }

    #[test]
    fn assigned_attnums_includes_generated_columns() {
        let spec = UpdateSpec {
            assignments: vec![(2, BoundExpr::null(TypeId::of(0)))],
            generated: vec![(4, BoundExpr::null(TypeId::of(0)))],
        };
        assert_eq!(assigned_attnums(&spec), vec![2, 4]);
    }

    #[test]
    fn serialization_failure_message_and_state() {
        let e = serialization_failure();
        assert!(e.sqlstate == SqlState::SERIALIZATION_FAILURE);
        assert_eq!(e.message, "could not serialize access due to concurrent update");
    }
}
