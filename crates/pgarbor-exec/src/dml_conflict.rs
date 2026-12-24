//! `INSERT ... ON CONFLICT` (lease EXE-30, sonnet). PG: `nodeModifyTable.c` (`ExecOnConflictUpdate`,
//! `ExecCheckIndexConstraints`), `execIndexing.c` (`ExecCheckIndexConstraints`). Spec: plan.rs
//! `ConflictSpec` / `ConflictPlanAction`.
//!
//! ## `insert_or_resolve(ex, td, root, conflict, full_row, state)`
//! 1. `dml_insert::check_new_row`, then `index_maint::find_conflict(ex, td, &full_row, arbiters)` where `arbiters = None` if
//!    `conflict.any_unique` else `Some(&conflict.arbiter_indexes)`. It locks the arbiter probe keys.
//! 2. No conflict: `dml_insert::store_new_row`; a 23505 from it propagates (no retry: the partial write of
//!    a failed attempt would stay in the heap); success -> `Inserted`. Record the new rowid in
//!    `state.touched`.
//! 3. Conflict + `DoNothing` -> `Skipped` (not counted, no RETURNING row); under READ COMMITTED the row
//!    is not locked. `DoUpdate` locks it as an UPDATE of the assigned columns would
//!    ([`update_lock`]), so that a FOR KEY SHARE does not wait when no key column is assigned.
//! 4. Conflict + `DoUpdate{assignments, where_}`:
//!    * the conflicting row was already inserted/updated by THIS statement (`rowid` in
//!      `state.touched`) -> `error::on_conflict_affects_row_twice()` (21000);
//!    * evaluation row = `existing_row ++ excluded_row` (`2 * ncols` slots: the planner rewrote
//!      `t.c`/`excluded.c` to those slots). `existing_row` = the conflict's latest image; `excluded_row`
//!      = the row proposed for insertion (`full_row`);
//!    * `where_` (if any) FALSE/NULL -> `Skipped` (row neither inserted nor updated, locks kept);
//!    * new row = existing row with `assignments` (`(attnum, expr)` evaluated over the evaluation row)
//!      applied;
//!    * `dml_update::apply_update(ex, td, rowid, &existing, new_row, modified_cols)` (BEFORE UPDATE
//!      triggers, then stored generated columns, constraints,
//!      heap write, index update, FK hooks); `state.touched.insert(rowid)`; result `Updated`.
//! The row lock taken by `find_conflict` is released only at transaction end (PG keeps it too).
use pgarbor_common::{Oid, PgError, Result};
use pgarbor_core::IsolationLevel;
use pgarbor_plan::plan::{ConflictPlanAction, ConflictSpec};
use pgarbor_sql::ir::{BoundExpr, ExprKind};
use pgarbor_types::{Datum, TypeId};
use std::collections::{HashMap, HashSet};

use pgarbor_core::locks::LockMode;
use crate::dml_insert;
use crate::partition;
use crate::dml_update;
use crate::error;
use crate::eval;
use crate::index_key;
use crate::index_maint::{self, ConflictRow};
use crate::tabledesc::IndexDesc;
use crate::runtime::Executor;
use crate::tabledesc::TableDesc;

/// Statement-level conflict bookkeeping.
// CONTRACT
#[derive(Debug, Default)]
pub struct ConflictState {
    /// Rows inserted or updated by the statement so far. Row ids are per table, and a partitioned
    /// target stores into several.
    pub touched: HashSet<(Oid, u64)>,
    /// How DO UPDATE locks a row of each table it met.
    pub(crate) locks: HashMap<Oid, LockMode>,
}

/// What happened to the proposed row.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub enum ConflictOutcome {
    Inserted { rowid: u64, row: Vec<Datum> },
    Updated { rowid: u64, old: Vec<Datum>, row: Vec<Datum> },
    Skipped,
}

/// Insert one proposed row with ON CONFLICT semantics (module docs, steps 1-4).
pub fn insert_or_resolve(
    ex: &mut Executor,
    td: &TableDesc,
    root: &TableDesc,
    conflict: &ConflictSpec,
    full_row: Vec<Datum>,
    state: &mut ConflictState,
) -> Result<ConflictOutcome> {
    let arbiters: Option<&[Oid]> = if conflict.any_unique { None } else { Some(conflict.arbiter_indexes.as_slice()) };
    // One probe, then one insert. The probe locks each arbiter key (`index_maint::find_conflict`), so a
    // concurrent inserter cannot claim it between probe and write. Any 23505 raised by the insert comes
    // from a non-arbiter index, or from a row that was not visible to the probe. It is a real violation,
    // so it propagates and the statement aborts. Retrying would find the entries this attempt already
    // wrote to the heap and to the other indexes, and would turn them into phantom rows.
    // DO NOTHING only needs to know that the row is there.
    let lock = match &conflict.action {
        ConflictPlanAction::DoNothing => None,
        ConflictPlanAction::DoUpdate { assignments, .. } => Some(match state.locks.get(&td.oid) {
            Some(mode) => *mode,
            None => {
                let mode = update_lock(ex, td, &leaf_columns(root, td, assignments));
                state.locks.insert(td.oid, mode);
                mode
            }
        }),
    };
    // The row must be valid even when it will not be stored (PG `ExecInsert`: `ExecConstraints` first).
    dml_insert::check_new_row(ex, td, &full_row, pgarbor_sql::ir::WcoKind::RlsInsert)?;
    if index_maint::speculative_arbiters(td, arbiters) {
        // PG `ExecInsert`: look, holding no key; insert speculatively; on a conflict look again.
        let mut ticks = 0u32;
        loop {
            ex.tick(&mut ticks)?;
            if let Some(found) = index_maint::find_conflict_holding(ex, td, &full_row, arbiters, lock, false)? {
                return resolve_conflict(ex, td, root, conflict, &full_row, (found, lock.unwrap_or(LockMode::ForUpdate)), state);
            }
            if let Some(rowid) = dml_insert::store_speculative_row(ex, td, &full_row, arbiters)? {
                state.touched.insert((td.oid, rowid));
                return Ok(ConflictOutcome::Inserted { rowid, row: full_row });
            }
        }
    }
    // PG computes the keys once to look and again to insert, holding no key while it computes. A
    // writer that took a key meanwhile sends it back to look.
    let computed: Vec<&IndexDesc> = td.indexes.iter().filter(|i| index_maint::computed_arbiter(i, arbiters)).collect();
    // The other arbiters' keys are held again from here on, so that no other writer takes one between the look and
    // the insert.
    let others: Vec<Oid> = td.indexes.iter().filter(|i| !index_maint::computed_arbiter(i, arbiters)).map(|i| i.oid).collect();
    let others: Vec<Oid> = others.into_iter().filter(|o| arbiters.is_none_or(|a| a.contains(o))).collect();
    let mut ready = Vec::new();
    let mut ticks = 0u32;
    loop {
        ex.tick(&mut ticks)?;
        if let Some(found) = index_maint::find_conflict_holding(ex, td, &full_row, arbiters, lock, computed.is_empty())? {
            return resolve_conflict(ex, td, root, conflict, &full_row, (found, lock.unwrap_or(LockMode::ForUpdate)), state);
        }
        ready.clear();
        for idx in &computed {
            if let Some(entry) = index_key::make_entry(ex, idx, 0, &full_row)? {
                if entry.probe.is_some() {
                    ready.push((idx.oid, entry));
                }
            }
        }
        if !computed.is_empty() {
            if let Some(found) = index_maint::find_conflict(ex, td, &full_row, Some(&others), lock)? {
                return resolve_conflict(ex, td, root, conflict, &full_row, (found, lock.unwrap_or(LockMode::ForUpdate)), state);
            }
        }
        let mut clear = true;
        for (idx, entry) in computed.iter().filter_map(|i| Some((i, ready.iter().find(|r| r.0 == i.oid)?))) {
            if let Some(probe) = &entry.1.probe {
                clear = clear && index_maint::claim_key(ex, td, idx, probe)?;
            }
        }
        if clear {
            break;
        }
    }
    let rowid = dml_insert::store_new_row_with(ex, td, &full_row, &mut ready)?;
    state.touched.insert((td.oid, rowid));
    Ok(ConflictOutcome::Inserted { rowid, row: full_row })
}

/// Resolve a conflict with a live row: DO NOTHING skips, DO UPDATE applies the assignments (module
/// docs, step 4).
fn resolve_conflict(
    ex: &mut Executor,
    td: &TableDesc,
    root: &TableDesc,
    conflict: &ConflictSpec,
    full_row: &[Datum],
    (found, lock): (ConflictRow, LockMode),
    state: &mut ConflictState,
) -> Result<ConflictOutcome> {
    let (assignments, where_) = match &conflict.action {
        ConflictPlanAction::DoNothing => return Ok(ConflictOutcome::Skipped),
        ConflictPlanAction::DoUpdate { assignments, where_ } => (assignments, where_),
    };
    let ConflictRow { rowid, row: existing, .. } = found;
    // A BEFORE INSERT trigger may have written the row too.
    if state.touched.contains(&(td.oid, rowid)) || crate::rowstore::written_since_query_start(ex, td.oid, rowid) {
        return Err(error::on_conflict_affects_row_twice());
    }
    let ncols = td.ncols();
    if existing.len() != ncols || full_row.len() != ncols {
        return Err(PgError::internal(format!(
            "ON CONFLICT row width mismatch: table has {ncols} columns, existing row has {}, proposed row has {}",
            existing.len(),
            full_row.len()
        )));
    }
    // The action's expressions number the columns of the INSERT target (`root`), whose layout a routed
    // partition (`td`) need not share: evaluate in that layout and convert the result back.
    let target = partition::convert_row(td, root, &existing);
    // PG `ExecOnConflictLockRow`: the row is locked whether or not WHERE lets the update happen.
    crate::rowstore::mark_locked(ex, td.oid, rowid, lock)?;
    let mut eval_row = build_eval_row(&target, &partition::convert_row(td, root, full_row));
    let first = eval_row.len() as u32;
    let system: Vec<(u32, i16)> = (first..).zip(conflict.system.iter().copied()).collect();
    eval_row.resize(eval_row.len() + system.len(), Datum::Null);
    ex.refresh_system_columns(&mut eval_row, td.oid, rowid, &system)?;
    // The existing row must pass the policies, then the views, before the statement's own WHERE may see it
    // (PG `ExecOnConflictUpdate`).
    for kind in [pgarbor_sql::ir::WcoKind::RlsConflict, pgarbor_sql::ir::WcoKind::ViewConflict] {
        crate::constraints::check_stored_wco(ex, td, rowid, &existing, kind)?;
    }
    if let Some(w) = where_ {
        if !eval::eval_qual(ex, w, &eval_row)? {
            return Ok(ConflictOutcome::Skipped);
        }
    }
    let mut new_row = target;
    dml_update::with_row_memo(ex, |ex| {
        for (attnum, expr) in assignments.iter() {
            let value = eval::eval(ex, expr, &eval_row)?;
            let slot = slot_index(root.ncols(), *attnum)?;
            new_row[slot] = value;
        }
        Ok(())
    })?;
    // SET expressions use the target layout. `apply_update` computes the stored generated columns of the
    // leaf, once, after its BEFORE UPDATE triggers.
    let new_row = partition::convert_row(root, td, &new_row);
    let modified = leaf_columns(root, td, assignments);
    // The value of column `n` is slot `n - 1` of the existing row that starts `eval_row`.
    let new = dml_update::computed_attnums(assignments, &[]);
    let new_values: Vec<_> = assignments.iter().filter(|(a, _)| new.contains(a)).cloned().collect();
    let mut computed = leaf_columns(root, td, &new_values);
    computed.extend(dml_update::computed_attnums(&[], &td.stored_generated));
    let Some(updated) = dml_update::apply_update(ex, td, rowid, &existing, new_row, Some(modified.as_slice()), &computed)? else {
        return Ok(ConflictOutcome::Skipped);
    };
    state.touched.insert((td.oid, rowid));
    Ok(ConflictOutcome::Updated { rowid, old: existing, row: updated })
}

/// The columns of `td` that `assignments` to columns of the INSERT target `root` change.
fn leaf_columns(root: &TableDesc, td: &TableDesc, assignments: &[(i16, BoundExpr)]) -> Vec<i16> {
    assignments
        .iter()
        .filter_map(|(attnum, _)| root.cols.iter().find(|c| c.attnum == *attnum))
        .filter_map(|c| td.col_by_name(&c.name).map(|leaf| leaf.attnum))
        .collect()
}

/// How DO UPDATE locks the row it is about to change (PG `ExecUpdateLockMode`): `ForUpdate` when a key column
/// is among the `assigned` ones or the stored generated ones computed from them, whatever the new value is.
fn update_lock(ex: &Executor, td: &TableDesc, assigned: &[i16]) -> LockMode {
    // A BEFORE trigger may change any column, so every generated column counts.
    let any = crate::triggers::has_row_before(ex.cx, td.oid, pgarbor_catalog::model::object::TriggerEvent::Update);
    let reads = |e: &BoundExpr| {
        e.any(&mut |e: &BoundExpr| matches!(e.kind, ExprKind::InputRef(slot) if assigned.iter().any(|c| i64::from(*c) == i64::from(slot) + 1)))
    };
    let changes = |c: i16| assigned.contains(&c) || td.stored_generated.iter().any(|(g, e)| *g == c && (any || reads(e)));
    if td.key_columns().any(changes) { LockMode::ForUpdate } else { LockMode::ForNoKeyUpdate }
}

/// Evaluation row for DO UPDATE: `existing ++ excluded` (planner layout, plan.rs `ConflictPlanAction`).
fn build_eval_row(existing: &[Datum], excluded: &[Datum]) -> Vec<Datum> {
    let mut row = Vec::with_capacity(existing.len() + excluded.len());
    row.extend_from_slice(existing);
    row.extend_from_slice(excluded);
    row
}

/// Slot index (`attnum - 1`) of an assignment target, checked against the table width.
fn slot_index(ncols: usize, attnum: i16) -> Result<usize> {
    usize::try_from(attnum)
        .ok()
        .and_then(|a| a.checked_sub(1))
        .filter(|&i| i < ncols)
        .ok_or_else(|| PgError::internal(format!("ON CONFLICT assignment targets invalid attribute number {attnum}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eval_row_is_existing_then_excluded() {
        let existing = vec![Datum::Int4(1), Datum::Int4(10)];
        let excluded = vec![Datum::Int4(1), Datum::Int4(5)];
        let row = build_eval_row(&existing, &excluded);
        assert_eq!(row, vec![Datum::Int4(1), Datum::Int4(10), Datum::Int4(1), Datum::Int4(5)]);
    }

    #[test]
    fn slot_index_maps_attnum_to_slot() {
        assert_eq!(slot_index(3, 1).ok(), Some(0));
        assert_eq!(slot_index(3, 3).ok(), Some(2));
        assert!(slot_index(3, 0).is_err());
        assert!(slot_index(3, -1).is_err());
        assert!(slot_index(3, 4).is_err());
    }

    #[test]
    fn touched_state_starts_empty() {
        let state = ConflictState::default();
        assert!(state.touched.is_empty());
    }
}
