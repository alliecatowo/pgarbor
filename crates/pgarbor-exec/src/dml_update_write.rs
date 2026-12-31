//! UPDATE value construction, trigger execution, and storage write helpers for [`super`].

use std::borrow::Cow;

use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_core::locks::LockMode;
use pgarbor_plan::plan::{ModifyTarget, UpdateSpec};
use pgarbor_sql::ir::{BoundExpr, ExprKind, WcoKind};
use pgarbor_types::Datum;

use super::{UpdateHints, UpdateWrite};
use crate::after;
use crate::constraints;
use crate::context::ExecContext;
use crate::eval;
use crate::index_maint;
use crate::rowstore;
use crate::runtime::Executor;
use crate::tabledesc::TableDesc;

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
    assign_values(ex, td, target, spec, input, &mut row)?;
    Ok(row)
}

fn assign_values(
    ex: &mut Executor,
    td: &TableDesc,
    target: &ModifyTarget,
    spec: &UpdateSpec,
    input: &[Datum],
    row: &mut [Datum],
) -> Result<()> {
    let n = td.ncols();
    // Every assignment is evaluated over the INPUT row (the old values), so order does not matter.
    // The columns of one `(a, b) = (SELECT ..)` come from one run of its sub-select.
    ex.per_row(|ex| {
        for (attnum, expr) in spec.assignments.iter() {
            let idx = slot(*attnum, n)?;
            if td.cols[idx].dropped {
                return Err(PgError::internal(format!("UPDATE assigns dropped attribute {attnum}")));
            }
            row[idx] = assignment_value(ex, target, expr, input)?;
        }
        Ok(())
    })?;
    ex.rt.carried.clear();
    for (attnum, expr) in &spec.carried {
        let method = assignment_value(ex, target, expr, input)?;
        let value = row.get(slot(*attnum, n)?);
        crate::carried::note(&mut ex.rt.carried, td, *attnum, value, &method);
    }
    Ok(())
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

/// Low-level in-place update used by ON CONFLICT DO UPDATE (`None`: a BEFORE trigger skipped the row)
/// (module docs step 4). `new_row` needs no stored generated columns. `modified_cols`: the assigned
/// attnums when known.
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
    computed: &[i16],
) -> Result<Option<Vec<Datum>>> {
    let write = UpdateWrite { modified_cols, updated: modified_cols.unwrap_or_default(), computed, change: "updated" };
    update_in_place_with(ex, td, rowid, old_row, new_row, write, (true, UpdateHints::default()))
}

/// BEFORE ROW triggers, stored generated columns (computed once, over what the triggers left: PG
/// `ExecUpdatePrepareSlot`), then [`store_update`].
pub(super) fn update_in_place_with(
    ex: &mut Executor,
    td: &TableDesc,
    rowid: u64,
    old_row: &[Datum],
    new_row: Vec<Datum>,
    write: UpdateWrite<'_>,
    (on_conflict, hints): (bool, UpdateHints),
) -> Result<Option<Vec<Datum>>> {
    let event = pgarbor_catalog::model::object::TriggerEvent::Update;
    let assigned = write.modified_cols;
    let updated = assigned.unwrap_or_default();
    let has_trigger = hints.has_trigger.unwrap_or_else(|| crate::triggers::has_row_before(ex.cx, td.oid, event));
    let new_row = if !has_trigger && td.stored_generated.is_empty() {
        new_row
    } else {
        let Some(r) = crate::triggers::before_row_computing(ex.cx, td, event, Some(old_row), new_row, updated, Some(rowid))? else {
            return Ok(None);
        };
        r
    };
    // PG `ExecCrossPartitionUpdate`: ON CONFLICT DO UPDATE may not move its row, even one named as a
    // leaf partition.
    if on_conflict
        && crate::partition::is_partition(&*ex.cx, td.oid)?
        && !crate::partition::check_partition_constraint(ex, td, &new_row)?
    {
        crate::constraints::check_rls_wco(ex, td, &new_row, WcoKind::RlsUpdate)?;
        return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "invalid ON UPDATE specification")
            .with_detail("The result tuple would appear in a different partition than the original tuple."));
    }
    let written = assigned.and_then(|cols| written_columns_cow(td, cols, has_trigger));
    // A part of this statement that its expressions ran (a WITH query read by SET) wrote the row in the meantime:
    // it is left as that wrote it (PG `TM_SelfModified` by the statement's own command).
    if crate::modify::written_by_statement(ex, td.oid, rowid, write.change)? {
        return Ok(None);
    }
    let store_write = UpdateWrite { modified_cols: written.as_deref(), updated, ..write };
    let store_hints = UpdateHints {
        has_trigger: hints.has_trigger,
        known_mode: hints.known_mode,
        known_header: hints.known_header.filter(|_| !has_trigger && ex.cx.stmt.view.is_none()),
        held_mode: hints.held_mode.filter(|_| !has_trigger && ex.cx.stmt.view.is_none()),
    };
    store_update_with_mode(ex, td, rowid, old_row, new_row, store_write, store_hints).map(Some)
}

/// The columns an UPDATE assigning `assigned` may have changed, for index maintenance: those and the
/// stored generated ones. `None`: any, because a BEFORE trigger may have changed them.
pub(crate) fn written_columns(cx: &ExecContext, td: &TableDesc, assigned: &[i16]) -> Option<Vec<i16>> {
    let has_trigger = crate::triggers::has_row_before(cx, td.oid, pgarbor_catalog::model::object::TriggerEvent::Update);
    written_columns_cow(td, assigned, has_trigger).map(Cow::into_owned)
}

fn written_columns_cow<'a>(td: &TableDesc, assigned: &'a [i16], has_trigger: bool) -> Option<Cow<'a, [i16]>> {
    if has_trigger {
        return None;
    }
    if td.stored_generated.is_empty() {
        return Some(Cow::Borrowed(assigned));
    }
    Some(Cow::Owned(
        assigned
            .iter()
            .copied()
            .chain(td.stored_generated.iter().map(|(attnum, _)| *attnum))
            .collect(),
    ))
}

/// Check and store the new row. `modified_cols`: see [`written_columns`]. `updated`: the assigned
/// columns; matching `UPDATE OF` triggers adds the generated ones itself. `change` names the running
/// command's change in the error for a row its BEFORE triggers or expressions already wrote
/// ([`rowstore::check_not_self_modified`]).
pub(crate) fn store_update(
    ex: &mut Executor,
    td: &TableDesc,
    rowid: u64,
    old_row: &[Datum],
    new_row: Vec<Datum>,
    write: UpdateWrite<'_>,
) -> Result<Vec<Datum>> {
    store_update_with_mode(ex, td, rowid, old_row, new_row, write, UpdateHints::default())
}

fn store_update_with_mode(
    ex: &mut Executor,
    td: &TableDesc,
    rowid: u64,
    old_row: &[Datum],
    new_row: Vec<Datum>,
    write: UpdateWrite<'_>,
    hints: UpdateHints,
) -> Result<Vec<Datum>> {
    let UpdateWrite { modified_cols, updated, computed, change } = write;
    let UpdateHints { known_mode, known_header, held_mode, .. } = hints;
    // A partition's new row must stay inside its bound (PG `ExecUpdateAct`: before the constraints).
    if crate::partition::is_partition(&*ex.cx, td.oid)? && !crate::partition::check_partition_constraint(ex, td, &new_row)? {
        return Err(crate::partition::partition_constraint_error(ex, td, &new_row));
    }
    constraints::enforce(ex, td, &new_row, WcoKind::RlsUpdate)?;
    if ex.cx.stmt.view.is_some() {
        rowstore::check_not_self_modified(ex, td.oid, rowid, change)?;
    }
    let update = crate::heap_space::Update::of(ex, td, old_row, &new_row)?;
    let mode = match known_mode {
        Some(m) => m,
        None if td.key_changed(old_row, &new_row) => LockMode::ForUpdate,
        None => LockMode::ForNoKeyUpdate,
    };
    let lock_held = held_mode.is_some_and(|held| {
        matches!(
            (held, mode),
            (LockMode::ForUpdate, _) | (LockMode::ForNoKeyUpdate, LockMode::ForNoKeyUpdate)
        )
    });
    rowstore::write_row_locked(
        ex,
        td,
        rowid,
        &new_row,
        rowstore::WriteRowOpts { mode, placement: update.placement(), computed, known_header, lock_held },
    )?;
    let rechecks = index_maint::update_entries(ex, td, rowid, old_row, &new_row, modified_cols)?;
    crate::heap_space::updated(ex, td, rowid, old_row, &update)?;
    crate::stat_counts::changed(ex, td, [0, 1, 0]);
    after::queue_row_events(ex, td, rowid, Some(old_row), Some(&new_row), &rechecks, updated)?;
    constraints::check_stored_wco(ex, td, rowid, &new_row, WcoKind::ViewCheck)?;
    crate::ddl_repl::record_logical_update(ex, td, old_row, &new_row);
    Ok(new_row)
}

/// 40001 for an EvalPlanQual situation that cannot be re-checked (joins / FROM sources).
pub(super) fn serialization_failure() -> PgError {
    PgError::new(SqlState::SERIALIZATION_FAILURE, "could not serialize access due to concurrent update")
}

/// The columns the UPDATE assigns, which `UPDATE OF` triggers are matched against (`crate::triggers`
/// adds the generated columns computed from them).
pub(crate) fn trigger_columns(spec: &UpdateSpec) -> Vec<i16> {
    spec.assignments.iter().map(|(attnum, _)| *attnum).collect()
}

/// Map a 1-based attnum to a slot of a row with `n` slots.
pub(crate) fn slot(attnum: i16, n: usize) -> Result<usize> {
    if attnum < 1 || attnum as usize > n {
        return Err(PgError::internal(format!("attribute number {attnum} out of range for {n} attributes")));
    }
    Ok(attnum as usize - 1)
}

/// Value of one SET expression over the input row. A `DEFAULT` (`SetToDefault`) that survived planning
/// is replaced by the column default, evaluated once per row (PG evaluates defaults per row).
pub(super) fn assignment_value(ex: &mut Executor, target: &ModifyTarget, expr: &BoundExpr, input: &[Datum]) -> Result<Datum> {
    if matches!(expr.kind, ExprKind::Const(_) | ExprKind::Param(_) | ExprKind::InputRef(_)) {
        return eval::eval(ex, expr, input);
    }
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
