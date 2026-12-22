//! `INSERT ... ON CONFLICT` (lease EXE-30, sonnet). PG: `nodeModifyTable.c` (`ExecOnConflictUpdate`,
//! `ExecCheckIndexConstraints`), `execIndexing.c` (`ExecCheckIndexConstraints`). Spec: plan.rs
//! `ConflictSpec` / `ConflictPlanAction`.
//!
//! ## `insert_or_resolve(ex, td, root, conflict, full_row, generated, state)`
//! 1. Loop (at most 8 attempts; a concurrent inserter can win the race between probe and write):
//!    `index_maint::find_conflict(ex, td, &full_row, arbiters)` where `arbiters = None` if
//!    `conflict.any_unique` else `Some(&conflict.arbiter_indexes)`.
//! 2. No conflict: `dml_insert::insert_row`; if it fails with 23505 (lost a race against a concurrent
//!    inserter) retry the loop (the probe now finds the winner); success -> `Inserted`. Record the new
//!    rowid in `state.touched`.
//! 3. Conflict + `DoNothing` -> `Skipped` (not counted, no RETURNING row).
//! 4. Conflict + `DoUpdate{assignments, where_}`:
//!    * the conflicting row was already inserted/updated by THIS statement (`rowid` in
//!      `state.touched`) -> `error::on_conflict_affects_row_twice()` (21000);
//!    * evaluation row = `existing_row ++ excluded_row` (`2 * ncols` slots: the planner rewrote
//!      `t.c`/`excluded.c` to those slots). `existing_row` = the conflict's latest image; `excluded_row`
//!      = the row proposed for insertion (`full_row`);
//!    * `where_` (if any) FALSE/NULL -> `Skipped` (row neither inserted nor updated, locks kept);
//!    * new row = existing row with `assignments` (`(attnum, expr)` evaluated over the evaluation row)
//!      applied, then stored generated columns recomputed (`dml_update::recompute_generated`);
//!    * `dml_update::apply_update(ex, td, rowid, &existing, new_row, modified_cols)` (constraints,
//!      heap write, index update, FK hooks); `state.touched.insert(rowid)`; result `Updated`.
//! The row lock taken by `find_conflict` is released only at transaction end (PG keeps it too).
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_plan::plan::{ConflictPlanAction, ConflictSpec};
use pgarbor_sql::ir::BoundExpr;
use pgarbor_types::{Datum, TypeId};
use std::collections::HashSet;

use crate::dml_insert;
use crate::partition;
use crate::dml_update;
use crate::error;
use crate::eval;
use crate::index_maint::{self, ConflictRow};
use crate::runtime::Executor;
use crate::tabledesc::TableDesc;

/// Attempts before giving up when concurrent inserters keep winning the probe/insert race (module docs).
const MAX_ATTEMPTS: usize = 8;

/// Statement-level conflict bookkeeping.
// CONTRACT
#[derive(Debug, Default)]
pub struct ConflictState {
    /// Rows inserted or updated by the statement so far. Row ids are per table, and a partitioned
    /// target stores into several.
    pub touched: HashSet<(Oid, u64)>,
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
    generated: &[(i16, BoundExpr)],
    state: &mut ConflictState,
) -> Result<ConflictOutcome> {
    let arbiters: Option<&[Oid]> = if conflict.any_unique { None } else { Some(conflict.arbiter_indexes.as_slice()) };
    let mut last_violation: Option<PgError> = None;
    for _ in 0..MAX_ATTEMPTS {
        if let Some(found) = index_maint::find_conflict(ex, td, &full_row, arbiters)? {
            return resolve_conflict(ex, td, root, conflict, &full_row, found, generated, state);
        }
        match dml_insert::insert_row(ex, td, full_row.clone()) {
            Ok(rowid) => {
                state.touched.insert((td.oid, rowid));
                return Ok(ConflictOutcome::Inserted { rowid, row: full_row });
            }
            // A concurrent inserter won the race after our probe: probe again, it now finds the winner.
            Err(e) if e.sqlstate == SqlState::UNIQUE_VIOLATION => last_violation = Some(e),
            Err(e) => return Err(e),
        }
    }
    Err(last_violation.unwrap_or_else(|| PgError::internal("ON CONFLICT: no insertion attempt was made")))
}

/// Resolve a conflict with a live row: DO NOTHING skips, DO UPDATE applies the assignments (module
/// docs, step 4).
fn resolve_conflict(
    ex: &mut Executor,
    td: &TableDesc,
    root: &TableDesc,
    conflict: &ConflictSpec,
    full_row: &[Datum],
    found: ConflictRow,
    generated: &[(i16, BoundExpr)],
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
    let eval_row = build_eval_row(&target, &partition::convert_row(td, root, full_row));
    if let Some(w) = where_ {
        if !eval::eval_qual(ex, w, &eval_row)? {
            return Ok(ConflictOutcome::Skipped);
        }
    }
    crate::constraints::check_rls_wco(ex, td, &existing, pgarbor_sql::ir::WcoKind::RlsConflict)?;
    let mut new_row = target;
    for (attnum, expr) in assignments.iter() {
        let value = eval::eval(ex, expr, &eval_row)?;
        let slot = slot_index(root.ncols(), *attnum)?;
        new_row[slot] = value;
    }
    // Stored generated columns are recomputed over the new row (PG `ExecOnConflictUpdate`).
    dml_update::recompute_generated(ex, generated, &mut new_row)?;
    let new_row = partition::convert_row(root, td, &new_row);
    let modified: Vec<i16> = modified_attnums(assignments, generated)
        .into_iter()
        .filter_map(|attnum| root.cols.iter().find(|c| c.attnum == attnum))
        .filter_map(|c| td.col_by_name(&c.name).map(|leaf| leaf.attnum))
        .collect();
    let Some(updated) = dml_update::apply_update(ex, td, rowid, &existing, new_row, Some(modified.as_slice()))? else {
        return Ok(ConflictOutcome::Skipped);
    };
    state.touched.insert((td.oid, rowid));
    Ok(ConflictOutcome::Updated { rowid, old: existing, row: updated })
}

/// Attnums whose values the DO UPDATE may change: the SET targets, then the recomputed stored generated
/// columns. Index maintenance uses this as its hint, so a generated column's indexes are refreshed too.
fn modified_attnums(assignments: &[(i16, BoundExpr)], generated: &[(i16, BoundExpr)]) -> Vec<i16> {
    assignments.iter().chain(generated.iter()).map(|(attnum, _)| *attnum).collect()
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
    fn modified_attnums_include_recomputed_generated_columns() {
        let set = vec![(1, BoundExpr::null(TypeId::INT4))];
        let generated = vec![(3, BoundExpr::null(TypeId::INT4))];
        assert_eq!(modified_attnums(&set, &generated), vec![1, 3]);
        assert_eq!(modified_attnums(&set, &[]), vec![1]);
    }

    #[test]
    fn touched_state_starts_empty() {
        let state = ConflictState::default();
        assert!(state.touched.is_empty());
    }
}
