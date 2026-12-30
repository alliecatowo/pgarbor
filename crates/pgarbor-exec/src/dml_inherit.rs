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
//! * to the foreign keys referencing the target, a moved row is updated, not deleted (`fk::queue_moved_actions`);
//! * RETURNING images are converted back to the target's layout;
//! * a row another transaction changed meanwhile is tested again in its latest version ([`changed_input`]).
use std::rc::Rc;

use pgarbor_catalog::model::RelKind;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_core::locks::LockMode;
use pgarbor_core::WaitPolicy;
use pgarbor_plan::plan::{ModifyTarget, UpdateSpec};
use pgarbor_sql::ir::WcoKind;
use pgarbor_types::{tid, Datum};

use crate::dml_delete;
use crate::dml_insert;
use crate::dml_update::{self, EpqPolicy};
use crate::error;
use crate::eval::eval_qual;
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
            // A foreign member's row has no identity.
            [Datum::Oid(_), Datum::Null] => Ok(None),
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

/// Member relation, EPQ policy, rowid, and lock mode for locking or re-checking a member row.
pub(crate) struct MemberLock<'a> {
    pub(crate) mtd: &'a TableDesc,
    pub(crate) policy: &'a EpqPolicy,
    pub(crate) rowid: u64,
    pub(crate) mode: LockMode,
}

/// Target member relation and rowid for an inheritance UPDATE.
pub struct MemberRow {
    pub member: Oid,
    pub rowid: u64,
}

/// Already-locked member row and its RLS check policy.
pub struct LockedMemberRow<'a> {
    pub mtd: &'a TableDesc,
    pub rowid: u64,
    pub old_member: Vec<Datum>,
    pub old_policy: Option<WcoKind>,
}

/// Modified and recomputed column sets for [`update_or_move`].
pub(crate) struct MemberUpdateCols<'a> {
    pub(crate) modified: &'a [i16],
    pub(crate) computed: &'a [i16],
}

/// READ COMMITTED EvalPlanQual for a row of `lock.mtd`, a member of the target `td`, that was just
/// locked in the later version `latest`: the statement's input row over again for that version, or
/// `None` when it no longer meets the statement's conditions.
pub(crate) fn changed_input(
    ex: &mut Executor,
    td: &TableDesc,
    lock: MemberLock<'_>,
    latest: &[Datum],
    input: &[Datum],
) -> Result<Option<Vec<Datum>>> {
    let MemberLock { mtd, policy, rowid, mode } = lock;
    let Some(quals) = policy.member(mtd.oid) else {
        let join = policy.join.as_ref().ok_or_else(concurrent_update)?;
        rowstore::mark_locked(ex, mtd.oid, rowid, mode)?;
        let mut row = partition::convert_row(mtd, td, latest);
        row.extend_from_slice(input.get(td.ncols()..).unwrap_or_default());
        ex.refresh_system_columns(&mut row, mtd.oid, rowid, &policy.system)?;
        return join.run(ex, &row, input);
    };
    rowstore::mark_locked(ex, mtd.oid, rowid, mode)?;
    let mut scanned = latest.to_vec();
    scanned.push(tid::from_rowid(rowid)?);
    let first = scanned.len() as u32;
    scanned.resize(scanned.len() + quals.system.len(), Datum::Null);
    let system: Vec<(u32, i16)> = (first..).zip(quals.system.iter().copied()).collect();
    ex.refresh_system_columns(&mut scanned, mtd.oid, rowid, &system)?;
    for qual in &quals.scan {
        if !eval_qual(ex, qual, &scanned)? {
            return Ok(None);
        }
    }
    let mut row = partition::convert_row(mtd, td, latest);
    row.extend_from_slice(input.get(td.ncols()..).unwrap_or_default());
    ex.refresh_system_columns(&mut row, mtd.oid, rowid, &policy.system)?;
    for qual in &quals.above {
        if !eval_qual(ex, qual, &row)? {
            return Ok(None);
        }
    }
    Ok(Some(row))
}

/// Whether locking a row of `mtd` failed because the member was dropped or truncated while this statement
/// waited for it: PG, which reads it as it is by then, finds no rows there.
fn gone_with_storage(ex: &mut Executor, mtd: &TableDesc, e: &PgError) -> bool {
    if e.sqlstate != SqlState::SERIALIZATION_FAILURE {
        return false;
    }
    // TRUNCATE leaves a mark on the storage, DROP TABLE takes the relation out of the catalog.
    ex.txn().storage_replaced(mtd.oid)
        || crate::utility::latest_catalog(ex.cx).is_ok_and(|now| now.relation(mtd.oid).is_none())
}

type LockedMember = (Vec<Datum>, Option<Vec<Datum>>);

/// Lock and read a member row; `None` when it is gone or, changed meanwhile, no longer meets the statement's
/// conditions. The second value is the input row over again for a changed row ([`changed_input`]).
/// `before_wait` runs first when another transaction is in the way, waiting or committed.
fn lock_member(
    ex: &mut Executor,
    td: &TableDesc,
    req: MemberLock<'_>,
    input: &[Datum],
    before_wait: impl FnOnce(&mut Executor) -> Result<()>,
) -> Result<Option<LockedMember>> {
    let MemberLock { mtd, policy, rowid, mode } = req;
    ex.txn().write_xid();
    let mut lock = match rowstore::lock_row(ex, mtd, rowid, mode, WaitPolicy::SkipLocked) {
        Err(e) if gone_with_storage(ex, mtd, &e) => return Ok(None),
        lock => lock.map_err(|e| rowstore::wait_context(ex, e, mtd, rowid, "updating"))?,
    };
    if matches!(lock, RowLock::NotAvailable | RowLock::Changed(_)) {
        before_wait(ex)?;
    }
    if matches!(lock, RowLock::NotAvailable) {
        lock = match rowstore::lock_row(ex, mtd, rowid, mode, WaitPolicy::Block) {
            Err(e) if gone_with_storage(ex, mtd, &e) => return Ok(None),
            lock => lock.map_err(|e| rowstore::wait_context(ex, e, mtd, rowid, "updating"))?,
        };
    }
    match lock {
        RowLock::Gone => rowstore::check_not_moved(ex, mtd.oid, rowid).map(|()| None),
        RowLock::Current(img) => Ok(Some((img, None))),
        RowLock::NotAvailable => Err(error::row_lock_not_available(&mtd.name)),
        RowLock::Changed(latest) => {
            let again = changed_input(ex, td, MemberLock { mtd, policy, rowid, mode }, &latest, input)?;
            Ok(again.map(|row| (latest, Some(row))))
        }
    }
}

type UpdatedMember = (Oid, Vec<Datum>, Oid, Vec<Datum>);
type MoveOutcome = (Option<Rc<TableDesc>>, Vec<Datum>);

/// UPDATE one row of member `row.member` of the target `td` (module docs). Returns the new image in
/// the target's layout.
pub fn update_member(
    ex: &mut Executor,
    td: &TableDesc,
    target: &ModifyTarget,
    spec: &UpdateSpec,
    policy: &EpqPolicy,
    input: &[Datum],
    row: MemberRow,
) -> Result<Option<UpdatedMember>> {
    let MemberRow { member, rowid } = row;
    let mtd = table_desc(&*ex.cx, member)?;
    rowstore::check_not_self_modified(ex, member, rowid, "updated")?;
    let mode = dml_update::member_lock_mode(ex, td, &mtd, target, spec, Some(input))?;
    // As in `dml_update::update_one`: PG computes the new row before it tries to write it, so a statement
    // that meets another transaction runs the assignments over the version it read, too.
    let mut first: Option<Vec<Datum>> = None;
    let req = MemberLock { mtd: &mtd, policy, rowid, mode };
    let locked = lock_member(ex, td, req, input, |ex| {
        if let Some(read) = input.get(..td.ncols()) {
            first = Some(dml_update::build_new_row(ex, td, target, spec, read, input)?);
        }
        Ok(())
    })?;
    let Some((old_member, changed)) = locked else { return Ok(None) };
    // The row did not change after all: what was computed then is its new version.
    let computed = first.filter(|_| changed.is_none());
    let input = changed.as_deref().unwrap_or(input);
    let locked = LockedMemberRow { mtd: &mtd, rowid, old_member, old_policy: None };
    write_member(ex, td, target, spec, input, locked, computed)
}

/// [`update_member`] for a row of `locked.mtd` that is locked: `locked.old_member` is its latest
/// version, and `input` the input row for that version.
pub fn update_locked_member(
    ex: &mut Executor,
    td: &TableDesc,
    target: &ModifyTarget,
    spec: &UpdateSpec,
    input: &[Datum],
    locked: LockedMemberRow<'_>,
) -> Result<Option<UpdatedMember>> {
    write_member(ex, td, target, spec, input, locked, None)
}

/// [`update_locked_member`]; `computed` is a new row the assignments have already made of this version.
fn write_member(
    ex: &mut Executor,
    td: &TableDesc,
    target: &ModifyTarget,
    spec: &UpdateSpec,
    input: &[Datum],
    locked: LockedMemberRow<'_>,
    computed: Option<Vec<Datum>>,
) -> Result<Option<UpdatedMember>> {
    let LockedMemberRow { mtd, rowid, old_member, old_policy } = locked;
    let old_parent = partition::convert_row(mtd, td, &old_member);
    let new_parent = match computed {
        Some(first) => {
            let mut row = old_parent.clone();
            for (attnum, _) in &spec.assignments {
                let idx = dml_update::slot(*attnum, td.ncols())?;
                if let (Some(to), Some(from)) = (row.get_mut(idx), first.get(idx)) {
                    *to = from.clone();
                }
            }
            row
        }
        None => dml_update::build_new_row(ex, td, target, spec, &old_parent, input)?,
    };
    // As in PostgreSQL, before the row triggers: one that skips the row must not hide a denial.
    if let Some(kind) = old_policy {
        crate::constraints::check_rls_wco(ex, td, &old_parent, kind)?;
    }
    let mut new_member = old_member.clone();
    let mut modified: Vec<i16> = Vec::new();
    let new_values = dml_update::computed_attnums(&spec.assignments, &[]);
    let mut computed = dml_update::computed_attnums(&[], &mtd.stored_generated);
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
            if new_values.contains(&c.attnum) {
                computed.push(mc.attnum);
            }
        }
    }
    let cols = MemberUpdateCols { modified: &modified, computed: &computed };
    let Some((leaf, stored)) = update_or_move(ex, td, mtd, rowid, &old_member, new_member, cols)? else {
        return Ok(None);
    };
    let (after, row) = match &leaf {
        Some(leaf) => (leaf.oid, partition::convert_row(leaf, td, &stored)),
        None => (mtd.oid, partition::convert_row(mtd, td, &stored)),
    };
    Ok(Some((mtd.oid, old_parent, after, row)))
}

/// UPDATE the row `rowid` of `mtd`, which belongs to the statement's (or the foreign key's) table
/// `td`, moving it when it leaves its partition. `new` needs no stored generated columns: they are
/// computed with the expressions of the relation that stores the row. Returns the partition it moved
/// to (`None`: updated in place) and the stored row in that relation's layout; `None` when a BEFORE
/// trigger skipped the row.
pub(crate) fn update_or_move(
    ex: &mut Executor,
    td: &TableDesc,
    mtd: &TableDesc,
    rowid: u64,
    old: &[Datum],
    new: Vec<Datum>,
    cols: MemberUpdateCols<'_>,
) -> Result<Option<MoveOutcome>> {
    let MemberUpdateCols { modified, computed } = cols;
    let event = pgarbor_catalog::model::object::TriggerEvent::Update;
    let new = crate::triggers::before_row_computing(ex.cx, mtd, event, Some(old), new, modified, Some(rowid))?;
    let Some(new) = new else { return Ok(None) };
    if partition::is_partition(&*ex.cx, mtd.oid)? && !partition::check_partition_constraint(ex, mtd, &new)? {
        // PG `ExecUpdateAct` leaves the UPDATE policies to the insert at the destination, whose
        // BEFORE INSERT triggers may still change the row.
        if td.kind != RelKind::PartitionedTable {
            return Err(partition::partition_constraint_error(ex, mtd, &new));
        }
        // Cross-partition UPDATE: delete here, insert through the target's routing.
        let queued = ex.cx.stmt.after.len();
        // A move deletes the row, which takes the strongest lock.
        rowstore::lock_row(ex, mtd, rowid, LockMode::ForUpdate, WaitPolicy::Block)
            .map_err(|e| rowstore::wait_context(ex, e, mtd, rowid, "deleting"))?;
        if !dml_delete::apply_delete(ex, mtd, rowid, old, "deleted")? {
            return Ok(None);
        }
        ex.txn().move_row_away(mtd.oid, rowid);
        crate::fk::drop_moved_actions(ex, td.oid, mtd.oid, queued);
        let root = table_desc(&*ex.cx, td.oid)?;
        let routed = partition::convert_row(mtd, &root, &new);
        let (leaf, leaf_row) = partition::route(ex, root, routed)?;
        let Some(leaf_row) = dml_insert::before_routed_insert(ex, &leaf, leaf_row)? else { return Ok(None) };
        // Checks the UPDATE policies.
        dml_insert::insert_moved_row(ex, &leaf, &leaf_row)?;
        crate::fk::queue_moved_actions(ex, td, mtd, &leaf, old, &leaf_row)?;
        return Ok(Some((Some(leaf), leaf_row)));
    }
    let written = dml_update::written_columns(ex.cx, mtd, modified);
    let write = dml_update::UpdateWrite { modified_cols: written.as_deref(), updated: modified, computed, change: "updated" };
    let stored = dml_update::store_update(ex, mtd, rowid, old, new, write)?;
    Ok(Some((None, stored)))
}

/// DELETE one row of member `member`; returns the deleted image in the target's layout.
pub fn delete_member(
    ex: &mut Executor,
    td: &TableDesc,
    policy: &EpqPolicy,
    input: &[Datum],
    member: Oid,
    rowid: u64,
) -> Result<Option<(Oid, Vec<Datum>)>> {
    let mtd = table_desc(&*ex.cx, member)?;
    dml_delete::check_before_delete(ex, &mtd, rowid, "deleted")?;
    let req = MemberLock { mtd: &mtd, policy, rowid, mode: LockMode::ForUpdate };
    let lock = lock_member(ex, td, req, input, |_| Ok(()))?;
    let Some((old_member, _)) = lock else { return Ok(None) };
    delete_locked_member(ex, td, &mtd, rowid, &old_member, None)
}

/// [`delete_member`] for a row of `mtd` that is locked: `old_member` is its latest version.
pub fn delete_locked_member(
    ex: &mut Executor,
    td: &TableDesc,
    mtd: &TableDesc,
    rowid: u64,
    old_member: &[Datum],
    old_policy: Option<WcoKind>,
) -> Result<Option<(Oid, Vec<Datum>)>> {
    let old_parent = partition::convert_row(mtd, td, old_member);
    if let Some(kind) = old_policy {
        crate::constraints::check_rls_wco(ex, td, &old_parent, kind)?;
    }
    if !dml_delete::apply_delete(ex, mtd, rowid, old_member, "deleted")? {
        return Ok(None);
    }
    Ok(Some((mtd.oid, old_parent)))
}
