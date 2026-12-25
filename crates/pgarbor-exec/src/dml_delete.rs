//! DELETE row processing (lease EXE-29). PG: `nodeModifyTable.c` (`ExecDelete`, EvalPlanQual).
//!
//! * [`delete_one`]: input row = `table row (ncols) ++ rowid ++ extra USING columns`;
//!   `rowstore::lock_row(.., ForUpdate, Block)` then exactly like `dml_update::update_one`'s locking
//!   step (`Gone` -> `None`; `Changed(latest)` -> EvalPlanQual per `EpqPolicy`: `quals == None` ->
//!   40001 `could not serialize access due to concurrent update`; else quals must still hold on `latest`).
//!   Then [`apply_delete`] and return the DELETED image (the RETURNING input).
//! * [`apply_delete`] (also used by FK cascades): `rowstore::delete_heap` + `index_maint::delete_entries`
//!   (entries are recomputed from `old_row`, which must be the exact stored image) + `after::queue_row_events`
//!   (parent-side actions: NO ACTION/RESTRICT checks, CASCADE, SET NULL/DEFAULT). Returns whether the
//!   heap key existed.
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_core::locks::LockMode;
use pgarbor_core::WaitPolicy;
use pgarbor_sql::ir::BoundExpr;
use pgarbor_types::Datum;

use crate::dml_update::EpqPolicy;
use crate::error;
use crate::eval;
use crate::after;
use crate::index_maint;
use crate::rowstore::{self, RowLock};
use crate::runtime::Executor;
use crate::tabledesc::TableDesc;

/// Message of the 40001 raised when a joined or multi-table DELETE meets a concurrently changed row
/// (PG `heapam_tuple_update` / `ExecDelete` under READ COMMITTED with no EPQ support here).
const CONCURRENT_UPDATE_MESSAGE: &str = "could not serialize access due to concurrent update";

/// The EvalPlanQual quals of `policy`, or the 40001 error when EPQ is unsupported for this plan
/// shape (`quals == None`, e.g. joins). `Some(empty)` means "no quals to re-check".
fn epq_quals(policy: &EpqPolicy) -> Result<&[BoundExpr]> {
    match &policy.quals {
        Some(quals) => Ok(quals.as_slice()),
        None => Err(PgError::new(SqlState::SERIALIZATION_FAILURE, CONCURRENT_UPDATE_MESSAGE)),
    }
}

/// Delete one target row (module docs). Returns the deleted image (`ncols` values; the caller appends
/// the USING columns for RETURNING), or `None` when the row is gone or no longer matches the quals.
pub fn delete_one(
    ex: &mut Executor,
    td: &TableDesc,
    policy: &EpqPolicy,
    input: &[Datum],
    rowid: u64,
) -> Result<Option<Vec<Datum>>> {
    let ncols = td.ncols();
    if input.len() < ncols {
        return Err(PgError::internal(format!(
            "DELETE input row has {} slots but table \"{}\" has {} columns",
            input.len(),
            td.name,
            ncols
        )));
    }

    let change = if policy.merge { "updated or deleted" } else { "deleted" };
    check_before_delete(ex, td, rowid, change)?;
    ex.txn().write_xid();
    let old: Vec<Datum> = match rowstore::lock_row(ex, td, rowid, LockMode::ForUpdate, WaitPolicy::Block)
        .map_err(|e| rowstore::wait_context(ex, e, td, rowid, "deleting"))?
    {
        // Deleted by a concurrent committed transaction (or by this one): nothing to delete.
        RowLock::Gone => return rowstore::check_not_moved(ex, td.oid, rowid).map(|()| None),
        // Cannot happen with WaitPolicy::Block; report it as the PG lock error rather than guessing.
        RowLock::NotAvailable => return Err(error::row_lock_not_available(&td.name)),
        RowLock::Current(img) => img,
        RowLock::Changed(latest) => {
            // READ COMMITTED EvalPlanQual: every qual must still hold on the latest version.
            if policy.member(td.oid).is_some() {
                let mode = LockMode::ForUpdate;
                if crate::dml_inherit::changed_input(ex, td, td, policy, &latest, input, rowid, mode)?.is_none() {
                    return Ok(None);
                }
            } else if let (None, Some(join)) = (&policy.quals, &policy.join) {
                rowstore::mark_locked(ex, td.oid, rowid, LockMode::ForUpdate)?;
                let row = crate::dml_update::latest_input(ex, td, &policy.system, &latest, input, rowid)?;
                if join.run(ex, &row, input)?.is_none() {
                    return Ok(None);
                }
            } else {
                let quals = epq_quals(policy)?;
                rowstore::mark_locked(ex, td.oid, rowid, LockMode::ForUpdate)?;
                let row = crate::dml_update::latest_input(ex, td, &policy.system, &latest, input, rowid)?;
                for q in quals {
                    if !eval::eval_qual(ex, q, &row)? {
                        return Ok(None);
                    }
                }
            }
            latest
        }
    };

    if !apply_delete(ex, td, rowid, &old, change)? {
        return Ok(None);
    }
    Ok(Some(old))
}

/// Fail if a nested command already wrote the row this one is about to delete. A table with BEFORE
/// DELETE triggers finds out while fetching the row for them, where PostgreSQL says "updated".
pub(crate) fn check_before_delete(ex: &Executor, td: &TableDesc, rowid: u64, change: &str) -> Result<()> {
    let event = pgarbor_catalog::model::object::TriggerEvent::Delete;
    let change = if crate::triggers::has_row_before(ex.cx, td.oid, event) { "updated" } else { change };
    rowstore::check_not_self_modified(ex, td.oid, rowid, change)
}

/// Remove a heap row and its index entries and queue its AFTER events (module docs).
/// `old_row` must be the exact stored image of row `rowid` (index entries are recomputed from it).
/// Returns `false` (and does nothing else) when the heap key does not exist in the transaction view.
/// `change`: see [`dml_update::store_update`](crate::dml_update::store_update).
pub fn apply_delete(ex: &mut Executor, td: &TableDesc, rowid: u64, old_row: &[Datum], change: &str) -> Result<bool> {
    let event = pgarbor_catalog::model::object::TriggerEvent::Delete;
    check_before_delete(ex, td, rowid, change)?;
    if crate::triggers::before_row(ex.cx, td, event, Some(old_row), Vec::new(), &[])?.is_none() {
        return Ok(false);
    }
    rowstore::check_not_self_modified(ex, td.oid, rowid, change)?;
    let old_size = crate::row_size::tuple_len(ex, td, old_row)?;
    let existed = rowstore::delete_sized_heap(ex, td.oid, rowid, Some(old_size))?;
    if !existed {
        return Ok(false);
    }
    index_maint::delete_entries(ex, td, rowid, old_row)?;
    crate::heap_space::deleted(ex, td, rowid, old_row)?;
    crate::stat_counts::changed(ex, td.oid, [0, 0, 1]);
    after::queue_row_events(ex, td, rowid, Some(old_row), None, &[], &[])?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn epq_without_quals_is_serialization_failure() {
        let policy = EpqPolicy::default();
        match epq_quals(&policy) {
            Ok(_) => panic!("EPQ without quals must fail"),
            Err(e) => {
                assert!(e.sqlstate == SqlState::SERIALIZATION_FAILURE);
                assert_eq!(e.message, CONCURRENT_UPDATE_MESSAGE);
            }
        }
    }

    #[test]
    fn epq_with_empty_quals_checks_nothing() {
        let policy = EpqPolicy { quals: Some(Vec::new()), ..EpqPolicy::default() };
        match epq_quals(&policy) {
            Ok(q) => assert!(q.is_empty()),
            Err(_) => panic!("empty quals must be accepted"),
        }
    }
    // End-to-end delete tests (heap and index removal, concurrent `Gone`, FK hook) need a live
    // Executor over EXE-02 / EXE-04 / EXE-32 and run in the central integration pass.
}
