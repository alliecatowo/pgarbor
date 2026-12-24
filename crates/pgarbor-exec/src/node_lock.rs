//! `LockRows` (`SELECT ... FOR UPDATE / NO KEY UPDATE / SHARE / KEY SHARE [NOWAIT | SKIP LOCKED]`)
//! (lease EXE-25, sonnet). PG: `nodeLockRows.c`. Layout: plan.rs `LockRowsNode`.
//!
//! For each input row and each `LockTarget{table_oid, rowid_slot}`: skip targets whose rowid slot is
//! NULL (outer-joined row without a match). A row of an inheritance member is locked in that member. Otherwise lock the heap row with
//! `rowstore::lock_row(ex, td, rowid, mode, policy)` where
//! * `mode`: `ForUpdate`, `ForNoKeyUpdate`, `ForShare`, `ForKeyShare` from `LockStrength`
//!   (`pgarbor_core::locks::LockMode`), policy: `Block` / `NoWait` / `SkipLocked` from `LockWait`;
//! * `RowLock::Gone` -> the row was deleted concurrently: drop the whole output row;
//! * `RowLock::Current(_)` -> keep the row;
//! * `RowLock::Changed(latest)` (READ COMMITTED) -> the target's slots (its columns from `LockTarget::start` on,
//!   and its system columns) get `latest`. When all targets are locked, the plan below runs again for this one row
//!   (`crate::recheck`): it may give another row, or none.
//! * `RowLock::NotAvailable`: `SkipLocked` -> drop the row; `NoWait` -> 55P03
//!   `error::row_lock_not_available(table_name)` (message `could not obtain lock on row in relation
//!   "t"`).
//! Rows are locked as they are pulled (lazy); output row = input row (with refreshed slots). A cursor pulls
//! them as they are fetched, long after its snapshot perhaps: a row its own transaction has written since is
//! dropped (PG `TM_SelfModified`), one that others have changed since is `Changed` whatever this statement's
//! snapshot sees.
use pgarbor_catalog::model::ObjKind;
use pgarbor_catalog::persist::keys::object_key;
use pgarbor_catalog::snapshot::ClassRef;
use pgarbor_common::{Oid, PgError, Result};
use pgarbor_core::locks::LockMode;
use pgarbor_core::WaitPolicy;
use pgarbor_plan::plan::{LockRowsNode, LockStrength, LockTarget, LockWait, PlanNode};
use pgarbor_types::Datum;
use std::rc::Rc;


use crate::build::BuildCtx;
use crate::dml_inherit::row_identity;
use crate::error::row_lock_not_available;
use crate::eval::eval_qual;
use crate::recheck::Recheck;
use crate::rowstore::{self, RowLock};
use crate::runtime::{Executor, Row, RowPosition, RowSource};
use crate::tabledesc::{table_desc, TableDesc};
use crate::txn::LatestRead;

/// One locked table, resolved at build time.
struct LockTargetRt {
    td: Rc<TableDesc>,
    /// Where the input row has the table's parts.
    slots: LockTarget,
    /// The tables its rows can come from, itself first.
    members: Vec<Oid>,
}

/// The `LockRows` operator (module docs). Owns copies of everything it needs.
struct LockRowsOp {
    /// Table and row id of the row returned last, one per target.
    last: Vec<Option<(Oid, u64)>>,
    tables_locked: bool,
    input: Box<dyn RowSource>,
    targets: Vec<LockTargetRt>,
    /// The plan below, to run again for a row that has changed.
    recheck: Recheck,
}

/// The tables `target` can lock rows of.
fn members_of(target: &LockTarget, env: &pgarbor_catalog::CatalogEnv) -> Vec<Oid> {
    match target.inherited {
        true => env.without_other_temp(env.snapshot().inheritance_tree(target.table_oid)),
        false => vec![target.table_oid],
    }
}

/// The table-level ROW SHARE lock of a locking clause (NOWAIT / SKIP LOCKED cover rows only).
pub(crate) fn lock_target_tables(ex: &mut Executor, targets: &[LockTarget]) -> Result<()> {
    let env = ex.cx.se.env.clone();
    for table in targets.iter().flat_map(|t| members_of(t, &env)) {
        let locked = ex.txn().lock_relation(table, LockMode::RowShare, WaitPolicy::Block);
        if locked.as_ref().is_err_and(crate::error::is_catalog_retry) {
            crate::node_scan::keep_members(ex, table);
        }
        if !locked? {
            let snapshot = ex.cx.se.env.snapshot();
            let name = snapshot.relation(table).map(|r| r.name.to_string()).unwrap_or_default();
            return Err(crate::error::relation_lock_not_available(&name));
        }
        ex.rt.target_locks.push((table, LockMode::RowShare));
    }
    Ok(())
}

pub fn build_lock_rows(node: &PlanNode, n: &LockRowsNode, b: &mut BuildCtx) -> Result<Box<dyn RowSource>> {
    let _ = node;
    let input = b.child(&n.input)?;
    if n.targets.iter().any(|t| t.table_oid == PG_CLASS) {
        if n.targets.len() > 1 {
            return Err(PgError::unimplemented("PLN-01", "row locks on pg_class together with other tables"));
        }
        let Some(target) = n.targets.first() else { return Err(PgError::internal("LockRows without a target")) };
        if !b.cx.se.options.explain_only {
            b.cx.txn.check_writable(command_name(target.strength))?;
        }
        return Ok(Box::new(LockClassRowsOp { input, target: target.clone(), started: false, returned: false }));
    }
    let mut targets = Vec::with_capacity(n.targets.len());
    for t in &n.targets {
        let td = b.table_desc(t.table_oid)?;
        if t.rowid_slot < t.start + td.ncols() as u32 {
            return Err(PgError::internal(format!(
                "LockRows target {} has rowid slot {} before the end of its {} column slots",
                t.table_oid,
                t.rowid_slot,
                td.ncols()
            )));
        }
        // PG `ExecCheckXactReadOnly`: a row lock needs write permission (ACL_UPDATE) on a non-temp relation.
        if !td.schema.starts_with("pg_temp") {
            if !b.cx.se.options.explain_only {
                b.cx.txn.check_writable(command_name(t.strength))?;
            }
        }
        targets.push(LockTargetRt { td, members: members_of(t, &b.cx.se.env), slots: t.clone() });
    }
    let recheck = Recheck::of(&n.input);
    recheck.open(b)?;
    Ok(Box::new(LockRowsOp { last: Vec::new(), input, targets, recheck, tables_locked: false }))
}

fn command_name(strength: LockStrength) -> &'static str {
    match strength {
        LockStrength::Update => "SELECT FOR UPDATE",
        LockStrength::NoKeyUpdate => "SELECT FOR NO KEY UPDATE",
        LockStrength::Share => "SELECT FOR SHARE",
        LockStrength::KeyShare => "SELECT FOR KEY SHARE",
    }
}

const PG_CLASS: Oid = 1259;

/// Row locks on `pg_class`. A row is the catalog record of its relation, which DDL locks as it writes it, so
/// a lock here and a GRANT or an ALTER of the relation wait for each other.
struct LockClassRowsOp {
    input: Box<dyn RowSource>,
    /// `rowid_slot` has the `oid` of the row.
    target: LockTarget,
    started: bool,
    /// A row was returned, so the statement cannot start again.
    returned: bool,
}

impl RowSource for LockClassRowsOp {
    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        if !self.started {
            lock_target_tables(ex, std::slice::from_ref(&self.target))?;
            ex.output_command()?;
            self.started = true;
        }
        loop {
            let Some(row) = self.input.next(ex)? else { return Ok(None) };
            let oid = match row.get(self.target.rowid_slot as usize) {
                Some(Datum::Oid(oid)) => *oid,
                Some(Datum::Null) => return Ok(Some(row)),
                _ => return Err(PgError::internal("pg_class row without an OID")),
            };
            let kind = match ex.cx.se.env.snapshot().class(oid) {
                Some(ClassRef::Index(_)) => ObjKind::Index,
                Some(ClassRef::Sequence(_)) => ObjKind::Sequence,
                _ => ObjKind::Relation,
            };
            let key = object_key(kind, oid);
            let mode = lock_mode(self.target.strength);
            match ex.txn().lock_and_read_latest(&key, mode, wait_policy(self.target.wait))? {
                LatestRead::Locked { changed: false, .. } => {}
                // Dropped meanwhile.
                LatestRead::Locked { value: None, .. } => continue,
                // The statement starts again and reads the new row, which it then holds.
                LatestRead::Locked { .. } if !self.returned => return Err(crate::error::catalog_retry()),
                LatestRead::Locked { .. } => {
                    return Err(PgError::unimplemented("PLN-01", "row locks on pg_class rows changed during the statement"))
                }
                LatestRead::NotAvailable => match self.target.wait {
                    LockWait::SkipLocked => continue,
                    LockWait::NoWait | LockWait::Block => return Err(row_lock_not_available("pg_class")),
                },
            }
            self.returned = true;
            return Ok(Some(row));
        }
    }

    fn rescan(&mut self, ex: &mut Executor, params: &[Datum]) -> Result<()> {
        self.input.rescan(ex, params)
    }
}

impl RowSource for LockRowsOp {
    fn positions(&self, out: &mut Vec<RowPosition>) {
        for (i, t) in self.targets.iter().enumerate() {
            let last = self.last.get(i).copied().flatten();
            // The other members gave no row to this one.
            out.extend(t.members.iter().map(|&table| {
                let rowid = last.filter(|(member, _)| *member == table).map(|(_, rowid)| rowid);
                RowPosition { table, rowid, locked: true }
            }));
        }
    }

    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        if !self.tables_locked {
            let targets: Vec<LockTarget> = self.targets.iter().map(|t| t.slots.clone()).collect();
            lock_target_tables(ex, &targets)?;
            self.tables_locked = true;
            // PG takes the command id of a locking query when it starts.
            ex.output_command()?;
        }
        loop {
            let row = match self.input.next(ex)? {
                Some(r) => r,
                None => {
                    self.last.clear();
                    return Ok(None);
                }
            };
            let rows: Vec<Option<(Oid, u64)>> = self.targets.iter().map(|t| identity(&row, t)).collect::<Result<_>>()?;
            if let Some(row) = lock_row_targets(ex, &self.targets, &rows, &self.recheck, row)? {
                self.last = rows;
                return Ok(Some(row));
            }
        }
    }

    fn rescan(&mut self, ex: &mut Executor, params: &[Datum]) -> Result<()> {
        self.input.rescan(ex, params)
    }
}

/// Table and row id of a target in the input row; `None` on an outer-joined side without a match.
fn identity(row: &[Datum], target: &LockTargetRt) -> Result<Option<(Oid, u64)>> {
    row_identity(row, Some(target.slots.rowid_slot), target.td.oid)
}

/// Lock every target of one input row (module docs), whose rows are `rows`. Returns the row to output, `None` when
/// it must be dropped (deleted or changed so that it does not match any more, or skipped).
fn lock_row_targets(
    ex: &mut Executor,
    targets: &[LockTargetRt],
    rows: &[Option<(Oid, u64)>],
    recheck: &Recheck,
    mut row: Row,
) -> Result<Option<Row>> {
    // The row as it was read, once one of its tables turns out to have a later version.
    let mut was = None;
    for (t, locked) in targets.iter().zip(rows) {
        // Outer-joined side without a match: nothing to lock.
        let Some((table, rowid)) = *locked else { continue };
        let member = if table == t.td.oid { Rc::clone(&t.td) } else { table_desc(&*ex.cx, table)? };
        let (wait, mode) = (t.slots.wait, lock_mode(t.slots.strength));
        let policy = wait_policy(wait);
        if rowstore::written_since_query_start(ex, table, rowid) {
            return Ok(None);
        }
        let read = rowstore::version_at_open(ex, table, rowid)?;
        let lock = match rowstore::lock_row_for_select(ex, &member, rowid, mode, policy)
            .map_err(|e| rowstore::wait_context(ex, e, &member, rowid, "locking"))? {
            // FOR KEY SHARE compared the version read with the latest one itself.
            RowLock::Current(latest) if mode != LockMode::ForKeyShare && read.is_some() && read != ex.rt.versions.latest(table, rowid) => RowLock::Changed(latest),
            lock => lock,
        };
        match lock {
            RowLock::Gone => return rowstore::check_not_moved(ex, table, rowid).map(|()| None),
            RowLock::Current(_) => rowstore::mark_locked(ex, table, rowid, mode)?,
            RowLock::Changed(latest) => {
                rowstore::mark_locked(ex, table, rowid, mode)?;
                let latest = crate::partition::convert_row(&member, &t.td, &latest);
                was.get_or_insert_with(|| row.clone());
                replace_table_slots(&mut row, t.slots.start as usize, t.td.ncols(), latest)?;
                ex.refresh_system_columns(&mut row, table, rowid, &t.slots.system)?;
            }
            RowLock::NotAvailable => match wait {
                LockWait::SkipLocked => return Ok(None),
                LockWait::NoWait | LockWait::Block => return Err(row_lock_not_available(&member.name)),
            },
        }
    }
    if was.is_some() {
        return recheck.run(ex, &row, was.as_deref().unwrap_or_default());
    }
    Ok(Some(row))
}

/// Map the SQL lock strength to the core lock mode (`FOR UPDATE` .. `FOR KEY SHARE`).
fn lock_mode(strength: LockStrength) -> LockMode {
    match strength {
        LockStrength::Update => LockMode::ForUpdate,
        LockStrength::NoKeyUpdate => LockMode::ForNoKeyUpdate,
        LockStrength::Share => LockMode::ForShare,
        LockStrength::KeyShare => LockMode::ForKeyShare,
    }
}

/// Map `NOWAIT` / `SKIP LOCKED` / plain blocking to the core wait policy.
fn wait_policy(wait: LockWait) -> WaitPolicy {
    match wait {
        LockWait::Block => WaitPolicy::Block,
        LockWait::NoWait => WaitPolicy::NoWait,
        LockWait::SkipLocked => WaitPolicy::SkipLocked,
    }
}

/// Overwrite the `ncols` slots starting at `start` with the latest committed image of the table
/// The rowid slot is untouched.
fn replace_table_slots(row: &mut Row, start: usize, ncols: usize, latest: Vec<Datum>) -> Result<()> {
    if latest.len() != ncols {
        return Err(PgError::internal(format!(
            "LockRows latest row image has {} values, expected {}",
            latest.len(),
            ncols
        )));
    }
    if start + ncols > row.len() {
        return Err(PgError::internal(format!(
            "LockRows table slots {}..{} are outside the input row of {} slots",
            start,
            start + ncols,
            row.len()
        )));
    }
    for (i, value) in latest.into_iter().enumerate() {
        row[start + i] = value;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use pgarbor_common::SqlState;

    #[test]
    fn strength_maps_to_lock_mode() {
        assert!(matches!(lock_mode(LockStrength::Update), LockMode::ForUpdate));
        assert!(matches!(lock_mode(LockStrength::NoKeyUpdate), LockMode::ForNoKeyUpdate));
        assert!(matches!(lock_mode(LockStrength::Share), LockMode::ForShare));
        assert!(matches!(lock_mode(LockStrength::KeyShare), LockMode::ForKeyShare));
    }

    #[test]
    fn wait_maps_to_policy() {
        assert!(matches!(wait_policy(LockWait::Block), WaitPolicy::Block));
        assert!(matches!(wait_policy(LockWait::NoWait), WaitPolicy::NoWait));
        assert!(matches!(wait_policy(LockWait::SkipLocked), WaitPolicy::SkipLocked));
    }

    #[test]
    fn null_rowid_slot_is_skipped() {
        let row = vec![Datum::Int4(1), Datum::Null];
        assert_eq!(row_identity(&row, Some(1), 9).unwrap(), None);
    }

    #[test]
    fn ctid_slot_gives_the_row_id() {
        let row = vec![Datum::Int4(1), pgarbor_types::tid::from_rowid(1000).unwrap()];
        assert_eq!(row_identity(&row, Some(1), 9).unwrap(), Some((9, 1000)));
    }

    #[test]
    fn bad_rowid_slots_are_internal_errors() {
        let row = vec![Datum::Int4(1), Datum::Text("x".to_string())];
        assert_eq!(row_identity(&row, Some(1), 9).unwrap_err().sqlstate, SqlState::INTERNAL_ERROR);
        assert_eq!(row_identity(&row, Some(5), 9).unwrap_err().sqlstate, SqlState::INTERNAL_ERROR);
    }

    #[test]
    fn replace_table_slots_only_touches_the_table_range() {
        // Input row: [a, b (table of 2 cols at start 0)] [x (other table col)] [rowid]
        let mut row = vec![Datum::Int4(1), Datum::Int4(2), Datum::Int4(9), Datum::Int8(7)];
        replace_table_slots(&mut row, 0, 2, vec![Datum::Int4(10), Datum::Int4(20)]).unwrap();
        assert_eq!(
            row,
            vec![Datum::Int4(10), Datum::Int4(20), Datum::Int4(9), Datum::Int8(7)]
        );
    }

    #[test]
    fn replace_table_slots_rejects_width_mismatch() {
        let mut row = vec![Datum::Int4(1), Datum::Int8(7)];
        let err = replace_table_slots(&mut row, 0, 1, vec![Datum::Int4(1), Datum::Int4(2)]).unwrap_err();
        assert_eq!(err.sqlstate, SqlState::INTERNAL_ERROR);
        assert_eq!(row, vec![Datum::Int4(1), Datum::Int8(7)]);
    }

    #[test]
    fn nowait_message_is_pg_exact() {
        let e = row_lock_not_available("t");
        assert_eq!(e.sqlstate, SqlState::LOCK_NOT_AVAILABLE);
        assert_eq!(e.message, "could not obtain lock on row in relation \"t\"");
    }
}
