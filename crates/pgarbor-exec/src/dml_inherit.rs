//! UPDATE / DELETE of rows that belong to inheritance children or partitions of the statement's
//! target (amendment pgarbor-exec-11). PG references: `nodeModifyTable.c` (`ExecUpdate`,
//! `ExecCrossPartitionUpdate`, `ExecDelete`), `execMain.c` (`ExecPartitionCheck`).
//!
//! The planner (`pgarbor_plan::inherit`) feeds the ModifyTable the PARENT's row layout; the rowid
//! slot of a row read from member `m` (not the target itself) holds `ROW(m, ctid)`. Here:
//! * the old member row is locked and read, assignments are evaluated over the parent-layout input
//!   row exactly as for the target, and the new values are mapped onto the member's columns by name;
//! * a partition whose new row violates its partition constraint moves: when the target is a
//!   partitioned table the row is deleted from the member and routed again from the target
//!   (`ExecCrossPartitionUpdate`); otherwise 23514 `new row for relation "p" violates partition
//!   constraint`;
//! * RETURNING images are converted back to the target's layout.
use pgarbor_catalog::model::RelKind;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_core::locks::LockMode;
use pgarbor_core::WaitPolicy;
use pgarbor_plan::plan::{ModifyTarget, UpdateSpec};
use pgarbor_types::{tid, Datum};

use crate::dml_delete;
use crate::dml_insert;
use crate::dml_update;
use crate::error;
use crate::partition;
use crate::rowstore::{self, RowLock};
use crate::runtime::Executor;
use crate::tabledesc::{table_desc, TableDesc};

/// `(relation, rowid)` of an UPDATE/DELETE input row: a plain `ctid` belongs to `target`,
/// `ROW(oid, ctid)` to an inheritance member. `Ok(None)` for a NULL slot (no target row).
pub fn row_identity(input: &[Datum], slot: Option<u32>, target: Oid) -> Result<Option<(Oid, u64)>> {
    let slot = slot.ok_or_else(|| PgError::internal("ModifyTable: missing rowid slot"))? as usize;
    match input.get(slot) {
        Some(d @ Datum::Int8(_)) => Ok(Some((target, tid::to_rowid(d)?))),
        Some(Datum::Record(fields)) => match fields.as_slice() {
            [Datum::Oid(m), d @ Datum::Int8(_)] => Ok(Some((*m, tid::to_rowid(d)?))),
            _ => Err(PgError::internal("ModifyTable: malformed member row identity")),
        },
        Some(Datum::Null) => Ok(None),
        Some(_) => Err(PgError::internal("ModifyTable: rowid slot is not a tid")),
        None => Err(PgError::internal("ModifyTable: rowid slot out of range")),
    }
}

fn concurrent_update() -> PgError {
    PgError::new(SqlState::SERIALIZATION_FAILURE, "could not serialize access due to concurrent update")
}

/// Lock and read a member row; `None` when it is gone.
fn lock_member(ex: &mut Executor, mtd: &TableDesc, rowid: u64) -> Result<Option<Vec<Datum>>> {
    match rowstore::lock_row(ex, mtd, rowid, LockMode::ForUpdate, WaitPolicy::Block)
        .map_err(|e| rowstore::wait_context(e, mtd, rowid, "updating"))?
    {
        RowLock::Gone => Ok(None),
        RowLock::Current(img) => Ok(Some(img)),
        RowLock::NotAvailable => Err(error::row_lock_not_available(&mtd.name)),
        RowLock::Changed(_) => Err(concurrent_update()),
    }
}

/// UPDATE one row of member `member` of the target `td` (module docs). Returns the new image in the
/// target's layout.
#[allow(clippy::too_many_arguments)]
pub fn update_member(
    ex: &mut Executor,
    td: &TableDesc,
    target: &ModifyTarget,
    spec: &UpdateSpec,
    input: &[Datum],
    member: Oid,
    rowid: u64,
) -> Result<Option<(Oid, Vec<Datum>, Oid, Vec<Datum>)>> {
    let mtd = table_desc(&*ex.cx, member)?;
    rowstore::check_not_self_modified(ex, member, rowid, "updated")?;
    let Some(old_member) = lock_member(ex, &mtd, rowid)? else { return Ok(None) };
    let old_parent = partition::convert_row(&mtd, td, &old_member);
    let new_parent = dml_update::build_new_row(ex, td, target, spec, &old_parent, input)?;
    let mut new_member = old_member.clone();
    let mut modified: Vec<i16> = Vec::new();
    for (i, c) in td.cols.iter().enumerate() {
        if c.dropped {
            continue;
        }
        if let Some(mc) = mtd.col_by_name(&c.name) {
            let slot = (mc.attnum - 1) as usize;
            if let (Some(dst), Some(v)) = (new_member.get_mut(slot), new_parent.get(i)) {
                *dst = v.clone();
            }
            if spec.assignments.iter().any(|(a, _)| *a == c.attnum) {
                modified.push(mc.attnum);
            }
        }
    }
    // The member's own generation expressions apply, not those of the statement's target.
    crate::triggers::recompute_stored(ex.cx, &mtd, &mut new_member)?;
    let event = pgarbor_catalog::model::object::TriggerEvent::Update;
    let has_trigger = crate::triggers::has_row_before(ex.cx, member, event);
    let updated = dml_update::updated_columns(&modified, &mtd.stored_generated, has_trigger);
    let Some(new_member) = crate::triggers::before_row(ex.cx, &mtd, event, Some(&old_member), new_member, &updated)? else {
        return Ok(None);
    };
    if partition::is_partition(&*ex.cx, member)? && !partition::check_partition_constraint(ex, &mtd, &new_member)? {
        // PG checks the UPDATE policies before the partition constraint; the insert below is checked
        // only as an INSERT, which this statement has no policies for.
        crate::constraints::check_rls_wco(ex, &mtd, &new_member, pgarbor_sql::ir::WcoKind::RlsUpdate)?;
        if td.kind != RelKind::PartitionedTable {
            return Err(partition::partition_constraint_error(ex, &mtd, &new_member));
        }
        // Cross-partition UPDATE: delete here, insert through the target's routing.
        let events = ex.cx.stmt.after.len();
        if !dml_delete::apply_delete(ex, &mtd, rowid, &old_member, "deleted")? {
            return Ok(None);
        }
        let root = table_desc(&*ex.cx, td.oid)?;
        let routed = partition::convert_row(&mtd, &root, &new_member);
        let (leaf, leaf_row) = partition::route(ex, root, routed)?;
        let Some(leaf_row) = dml_insert::before_routed_insert(ex, &leaf, leaf_row)? else { return Ok(None) };
        // A BEFORE INSERT trigger of the destination may have changed the row.
        crate::constraints::check_rls_wco(ex, &leaf, &leaf_row, pgarbor_sql::ir::WcoKind::RlsUpdate)?;
        dml_insert::insert_row(ex, &leaf, leaf_row.clone())?;
        let root = table_desc(&*ex.cx, td.oid)?;
        let old_root = partition::convert_row(&mtd, &root, &old_member);
        let new_root = partition::convert_row(&leaf, &root, &leaf_row);
        crate::fk::requeue_moved_row(ex, &root, events, &old_root, &new_root)?;
        return Ok(Some((member, old_parent, leaf.oid, partition::convert_row(&leaf, td, &leaf_row))));
    }
    let hint = if has_trigger { None } else { Some(updated.as_slice()) };
    let stored = dml_update::store_update(ex, &mtd, rowid, &old_member, new_member, hint, &updated, "updated")?;
    Ok(Some((member, old_parent, member, partition::convert_row(&mtd, td, &stored))))
}

/// DELETE one row of member `member`; returns the deleted image in the target's layout.
pub fn delete_member(ex: &mut Executor, td: &TableDesc, member: Oid, rowid: u64) -> Result<Option<(Oid, Vec<Datum>)>> {
    let mtd = table_desc(&*ex.cx, member)?;
    dml_delete::check_before_delete(ex, &mtd, rowid, "deleted")?;
    let Some(old_member) = lock_member(ex, &mtd, rowid)? else { return Ok(None) };
    if !dml_delete::apply_delete(ex, &mtd, rowid, &old_member, "deleted")? {
        return Ok(None);
    }
    Ok(Some((member, partition::convert_row(&mtd, td, &old_member))))
}
