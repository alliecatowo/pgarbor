//! Bulk DELETE and RETURNING / self-modification helpers for [`super`].

use pgarbor_catalog::model::{RelKind, TriggerEvent};
use pgarbor_common::{PgError, Result};
use pgarbor_core::locks::LockMode;
use pgarbor_core::WaitPolicy;
use pgarbor_plan::plan::ModifyOp;
use pgarbor_types::Datum;

use crate::runtime::{Executor, Row};
use crate::tabledesc::TableDesc;

use super::ModifyTableOp;

impl ModifyTableOp {
    /// Attempt an O(log N) table-wide bulk DELETE via `RangeDelete` without decoding tuples or
    /// materializing `Vec<Row>`. Returns `Ok(None)` when any precondition fails.
    pub(super) fn try_bulk_delete(&self, ex: &mut Executor, td: &TableDesc) -> Result<Option<u64>> {
        if self.op != ModifyOp::Delete
            || !self.is_full_table_seq_scan
            || td.kind != RelKind::Table
            || !self.returning.is_empty()
            || !self.target.wco.is_empty()
            || !td.fks_in.is_empty()
            || !td.unfinished.is_empty()
            || ex.cx.stmt.view.is_some()
            || !ex.txn().can_bulk_write()
            || crate::ddl_repl::has_logical_slots(ex)
            || td.oid == u32::MAX
            || td.indexes.iter().any(|i| i.oid == u32::MAX)
        {
            return Ok(None);
        }
        {
            let snap = ex.se().env.snapshot();
            let Some(rel) = snap.relation(td.oid) else { return Ok(None) };
            if rel.row_security
                || rel.force_row_security
                || snap.is_partitioned(td.oid)
                || !snap.inheritance_children(td.oid).is_empty()
                || !snap.partition_children(td.oid).is_empty()
            {
                return Ok(None);
            }
            if snap.triggers_of(td.oid).any(|t| {
                t.events.contains(&TriggerEvent::Delete)
                    && (t.row || t.old_table.is_some() || t.new_table.is_some())
            }) {
                return Ok(None);
            }
        }
        let mut prefix_bufs: Vec<[u8; 4]> = Vec::with_capacity(1 + td.indexes.len());
        prefix_bufs.push(td.oid.to_be_bytes());
        for idx in &td.indexes {
            prefix_bufs.push(idx.oid.to_be_bytes());
        }
        let prefix_refs: Vec<&[u8]> = prefix_bufs.iter().map(|b| &b[..]).collect();
        if ex.txn().has_other_key_locks_with_prefixes(&prefix_refs) {
            return Ok(None);
        }
        let Some(next_td) = td.oid.checked_add(1) else {
            return Ok(None);
        };
        let Some(idx_ranges) = td
            .indexes
            .iter()
            .map(|idx| Some((idx.oid.to_be_bytes(), idx.oid.checked_add(1)?.to_be_bytes())))
            .collect::<Option<Vec<_>>>()
        else {
            return Ok(None);
        };
        // Upgrade table lock to Exclusive (NoWait) so no concurrent writer can slip in between
        // count_prefix_range and delete_range or modify rows covered by RangeDelete without seeing
        // per-row locks; concurrent SELECT (AccessShare) readers remain unblocked.
        if !ex.txn().lock_relation(td.oid, LockMode::Exclusive, WaitPolicy::NoWait)? {
            return Ok(None);
        }

        let heap_start = td.oid.to_be_bytes();
        let heap_end = next_td.to_be_bytes();
        let count = ex.txn().count_prefix_range(&heap_start, &heap_end)?;
        if count == 0 {
            ex.txn().unlock_relation(td.oid, LockMode::Exclusive)?;
        } else if count < 10_000 {
            ex.txn().unlock_relation(td.oid, LockMode::Exclusive)?;
            return Ok(None);
        } else {
            ex.txn().write_xid();
            ex.txn().delete_range(&heap_start, &heap_end)?;
            for (s, e) in &idx_ranges {
                ex.txn().delete_range(s, e)?;
            }
            let pos_lo = pgarbor_common::rowver::positions_key(td.oid);
            let pos_hi = pgarbor_common::rowver::positions_key(next_td);
            ex.txn().delete_range(&pos_lo, &pos_hi)?;
            let gap_lo = pgarbor_common::rowver::vacated_key(td.oid, 0);
            let gap_hi = pgarbor_common::rowver::vacated_key(next_td, 0);
            ex.txn().delete_range(&gap_lo[..12], &gap_hi[..12])?;
            let (spc_lo, spc_hi) = crate::heap_space::record_range(td.oid);
            if let std::ops::Bound::Excluded(hi) = spc_hi {
                ex.txn().delete_range(&spc_lo, &hi)?;
            }
            crate::stat_counts::changed(ex, td, [0, 0, count as i64]);
            ex.cx.stmt.rows_modified += count;
        }
        Ok(Some(count))
    }
}

/// Append one row version and its relation OID to the RETURNING input row, or NULLs when there is none.
pub(crate) fn push_version(out: &mut Row, version: Option<(&[Datum], pgarbor_common::Oid)>, ncols: usize) {
    match version {
        Some((row, table)) => {
            out.extend_from_slice(row);
            out.push(Datum::Oid(table));
        }
        None => out.resize(out.len() + ncols + 1, Datum::Null),
    }
}

/// RETURNING input row: the stored image followed by the input's extra FROM/USING columns.
pub(crate) fn returning_input(mut image: Row, input: &[Datum], extra_from: Option<usize>) -> Row {
    if let Some(from) = extra_from
        && let Some(extra) = input.get(from..) {
            image.extend_from_slice(extra);
        }
    image
}

/// Note that a data-modifying part of the running query wrote a row, and what it left there.
pub(super) fn mark_modified(ex: &mut Executor, table: pgarbor_common::Oid, rowid: u64) -> Result<()> {
    let left = row_image(ex, table, rowid)?;
    ex.rt.modified_rows.insert((table, rowid), left);
    Ok(())
}

fn row_image(ex: &Executor, table: pgarbor_common::Oid, rowid: u64) -> Result<Option<Vec<u8>>> {
    ex.cx.txn.get(&crate::rowstore::row_key(table, rowid))
}

/// Whether another part of this query wrote the row, which is then left alone. PG `TM_SelfModified`:
/// it is an error if a command nested in the query wrote it again since.
pub(crate) fn written_by_statement(ex: &Executor, table: pgarbor_common::Oid, rowid: u64, change: &str) -> Result<bool> {
    let Some(left) = ex.rt.modified_rows.get(&(table, rowid)) else { return Ok(false) };
    if *left != row_image(ex, table, rowid)? {
        return Err(crate::error::tuple_already_modified(change));
    }
    Ok(true)
}

/// Whether partition `leaf` stores its rows as `root` lays them out, dropped columns included.
fn has_layout_of(ex: &Executor, leaf: pgarbor_common::Oid, root: pgarbor_common::Oid) -> Result<bool> {
    let leaf = crate::tabledesc::table_desc(&*ex.cx, leaf)?;
    let root = crate::tabledesc::table_desc(&*ex.cx, root)?;
    Ok(leaf.cols.len() == root.cols.len()
        && leaf.cols.iter().zip(&root.cols).all(|(a, b)| a.dropped == b.dropped && (a.dropped || a.name == b.name)))
}

/// The same for a row an UPDATE moved from partition `source` to `dest`; `new` and `old` say whose
/// system columns RETURNING reads. The new row comes from a slot without them when only the source
/// needed converting. The old one has them only when neither side did.
pub(super) fn check_moved_system(
    ex: &Executor,
    root: pgarbor_common::Oid,
    source: pgarbor_common::Oid,
    dest: pgarbor_common::Oid,
    new: bool,
    old: bool,
) -> Result<()> {
    if source == dest || !(new || old) {
        return Ok(());
    }
    let source_same = has_layout_of(ex, source, root)?;
    let dest_same = has_layout_of(ex, dest, root)?;
    if (old && !(source_same && dest_same)) || (new && !source_same && dest_same) {
        return Err(no_system_column());
    }
    Ok(())
}

fn no_system_column() -> PgError {
    PgError::new(pgarbor_common::SqlState::FEATURE_NOT_SUPPORTED, "cannot retrieve a system column in this context")
}

/// Fail as PG's `tts_virtual_getsysattr` does when `leaf` has the layout of the partitioned `root`: PG then
/// returns the routed row from the slot the statement built. A partition that needs its rows converted
/// has a slot of its own, which has the system columns.
pub(crate) fn check_routed_system(ex: &Executor, root: pgarbor_common::Oid, leaf: pgarbor_common::Oid) -> Result<()> {
    if has_layout_of(ex, leaf, root)? {
        return Err(no_system_column());
    }
    Ok(())
}
