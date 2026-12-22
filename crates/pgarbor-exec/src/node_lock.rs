//! `LockRows` (`SELECT ... FOR UPDATE / NO KEY UPDATE / SHARE / KEY SHARE [NOWAIT | SKIP LOCKED]`)
//! (lease EXE-25, sonnet). PG: `nodeLockRows.c`. Layout: plan.rs `LockRowsNode`.
//!
//! For each input row and each `LockTarget{table_oid, rowid_slot}`: skip targets whose rowid slot is
//! NULL (outer-joined row without a match). Otherwise lock the heap row with
//! `rowstore::lock_row(ex, td, rowid, mode, policy)` where
//! * `mode`: `ForUpdate`, `ForNoKeyUpdate`, `ForShare`, `ForKeyShare` from `LockStrength`
//!   (`pgarbor_core::locks::LockMode`), policy: `Block` / `NoWait` / `SkipLocked` from `LockWait`;
//! * `RowLock::Gone` -> the row was deleted concurrently: drop the whole output row;
//! * `RowLock::Current(_)` -> keep the row;
//! * `RowLock::Changed(latest)` (READ COMMITTED) -> EvalPlanQual lite: replace the target's slots (the first
//!   `ncols` slots of that table's range in the input row, located by `rowid_slot - ncols`) with `latest`
//!   and check the query's WHERE again; a row that no longer passes is dropped. That covers queries of
//!   one table: the conditions of a join are NOT evaluated again (known gap), and a row with several
//!   targets raises 40001 `could not serialize access due to concurrent update`.
//! * `RowLock::NotAvailable`: `SkipLocked` -> drop the row; `NoWait` -> 55P03
//!   `error::row_lock_not_available(table_name)` (message `could not obtain lock on row in relation
//!   "t"`).
//! Rows are locked as they are pulled (lazy); output row = input row (with refreshed slots). A cursor pulls
//! them as they are fetched, long after its snapshot perhaps: a row its own transaction has written since is
//! dropped (PG `TM_SelfModified`), one that others have changed since is `Changed` whatever this statement's
//! snapshot sees.
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_core::locks::LockMode;
use pgarbor_core::WaitPolicy;
use pgarbor_plan::plan::{LockRowsNode, LockStrength, LockWait, NodeKind, PlanNode};
use pgarbor_sql::ir::BoundExpr;
use pgarbor_types::Datum;
use std::rc::Rc;


use crate::build::BuildCtx;
use crate::error::row_lock_not_available;
use crate::eval::eval_qual;
use crate::rowstore::{self, RowLock};
use crate::runtime::{Executor, Row, RowPosition, RowSource};
use crate::dml_inherit::row_identity;
use crate::tabledesc::{table_desc, TableDesc};

/// One locked table, resolved at build time.
struct LockTargetRt {
    /// The tables its rows are read from, if it is the head of an inheritance tree.
    members: Vec<Oid>,
    td: Rc<TableDesc>,
    /// Input slot holding the table's rowid.
    rowid_slot: usize,
    /// Number of attribute slots of the table (`td.ncols()`).
    ncols: usize,
    /// First input slot of the table's columns (`rowid_slot - ncols`).
    start: usize,
    /// Input slots of its system columns.
    system: Vec<(u32, i16)>,
}

/// The `LockRows` operator (module docs). Owns copies of everything it needs.
struct LockRowsOp {
    /// Row ids of the row returned last, one per target.
    last: Vec<Option<(Oid, u64)>>,
    tables_locked: bool,
    input: Box<dyn RowSource>,
    strength: LockStrength,
    wait: LockWait,
    targets: Vec<LockTargetRt>,
    /// The conditions on a row of the only table, over the input row.
    quals: Vec<BoundExpr>,
}

/// The conditions to check again for a changed row, when the input reads one table.
fn quals_of(input: &PlanNode) -> Result<Vec<BoundExpr>> {
    let mut scan = input;
    while let NodeKind::Sort(sort) = &scan.kind {
        scan = &sort.input;
    }
    Ok(crate::modify::epq_policy(scan)?.quals.unwrap_or_default())
}

/// The table-level ROW SHARE lock of a locking clause (NOWAIT / SKIP LOCKED cover rows only).
pub(crate) fn lock_target_tables(ex: &mut Executor, tables: impl Iterator<Item = Oid>) -> Result<()> {
    for table in tables {
        if !ex.txn().lock_relation(table, LockMode::RowShare, WaitPolicy::Block)? {
            let snapshot = ex.cx.se.env.snapshot();
            let name = snapshot.relation(table).map(|r| r.name.to_string()).unwrap_or_default();
            return Err(crate::error::relation_lock_not_available(&name));
        }
    }
    Ok(())
}

pub fn build_lock_rows(node: &PlanNode, n: &LockRowsNode, b: &mut BuildCtx) -> Result<Box<dyn RowSource>> {
    let _ = node;
    let input = b.child(&n.input)?;
    let mut targets = Vec::with_capacity(n.targets.len());
    for t in &n.targets {
        let td = b.table_desc(t.table_oid)?;
        let ncols = td.ncols();
        let rowid_slot = t.rowid_slot as usize;
        if rowid_slot < ncols {
            return Err(PgError::internal(format!(
                "LockRows target {} has rowid slot {} before its {} column slots",
                t.table_oid, rowid_slot, ncols
            )));
        }
        // PG `ExecCheckXactReadOnly`: a row lock needs write permission (ACL_UPDATE) on a non-temp relation.
        if !td.schema.starts_with("pg_temp") {
            let what = match n.strength {
                LockStrength::Update => "SELECT FOR UPDATE",
                LockStrength::NoKeyUpdate => "SELECT FOR NO KEY UPDATE",
                LockStrength::Share => "SELECT FOR SHARE",
                LockStrength::KeyShare => "SELECT FOR KEY SHARE",
            };
            if !b.cx.se.options.explain_only {
                b.cx.txn.check_writable(what)?;
            }
        }
        let mut members = Vec::new();
        let snapshot = b.cx.se.env.snapshot();
        let tree = snapshot.inheritance_tree(t.table_oid);
        if tree.len() > 1 {
            crate::trigger_stats::add_scanned(&n.input, &mut members);
            members.retain(|m| tree.contains(m));
        }
        targets.push(LockTargetRt { members, td, rowid_slot, ncols, start: rowid_slot - ncols, system: t.system.clone() });
    }
    let quals = quals_of(&n.input)?;
    Ok(Box::new(LockRowsOp { last: Vec::new(), input, strength: n.strength, wait: n.wait, targets, quals, tables_locked: false }))
}

impl RowSource for LockRowsOp {
    fn positions(&self, out: &mut Vec<RowPosition>) {
        for (i, t) in self.targets.iter().enumerate() {
            let last = self.last.get(i).copied().flatten();
            if t.members.is_empty() {
                out.push(RowPosition { table: t.td.oid, rowid: last.map(|l| l.1), locked: true });
            }
            for &table in &t.members {
                out.push(RowPosition { table, rowid: last.filter(|l| l.0 == table).map(|l| l.1), locked: true });
            }
        }
    }

    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        if !self.tables_locked {
            let snapshot = ex.cx.se.env.snapshot().clone();
            let tables: Vec<Oid> = self.targets.iter().flat_map(|t| snapshot.inheritance_tree(t.td.oid)).collect();
            lock_target_tables(ex, tables.into_iter())?;
            self.tables_locked = true;
            // PG takes the command id of a locking query when it starts.
            ex.output_command()?;
        }
        loop {
            let mut row = match self.input.next(ex)? {
                Some(r) => r,
                None => {
                    self.last.clear();
                    return Ok(None);
                }
            };
            if lock_row_targets(ex, &self.targets, &self.quals, self.strength, self.wait, &mut row)? {
                self.last = self.targets.iter().map(|t| identity_of(&row, t)).collect::<Result<_>>()?;
                return Ok(Some(row));
            }
        }
    }

    fn rescan(&mut self, ex: &mut Executor, params: &[Datum]) -> Result<()> {
        self.input.rescan(ex, params)
    }
}

/// Lock every target of one input row (module docs). Returns `Ok(true)` when the row is kept (with
/// refreshed slots) and `Ok(false)` when it must be dropped (deleted or changed so that it does not match
/// any more, or skipped).
fn lock_row_targets(
    ex: &mut Executor,
    targets: &[LockTargetRt],
    quals: &[BoundExpr],
    strength: LockStrength,
    wait: LockWait,
    row: &mut Row,
) -> Result<bool> {
    let multi = targets.len() > 1;
    let mut changed = false;
    for t in targets {
        let (table, rowid) = match identity_of(row, t)? {
            Some(identity) => identity,
            // Outer-joined side without a match: nothing to lock.
            None => continue,
        };
        let member = if table == t.td.oid { None } else { Some(table_desc(&*ex.cx, table)?) };
        let td = member.as_ref().unwrap_or(&t.td);
        let mode = lock_mode(strength);
        let policy = wait_policy(wait);
        if rowstore::written_since_query_start(ex, table, rowid) {
            return Ok(false);
        }
        let read = rowstore::version_at_open(ex, table, rowid)?;
        let lock = match rowstore::lock_row(ex, td, rowid, mode, policy)? {
            RowLock::Current(latest) if read.is_some() && read != ex.rt.versions.latest(table, rowid) => RowLock::Changed(latest),
            lock => lock,
        };
        match lock {
            RowLock::Gone => return Ok(false),
            RowLock::Current(_) => rowstore::mark_locked(ex, table, rowid, mode)?,
            RowLock::Changed(latest) => {
                // The conditions to check again are those on the columns of the table itself, not of a member.
                if multi || member.is_some() {
                    return Err(concurrent_update_error());
                }
                rowstore::mark_locked(ex, t.td.oid, rowid, mode)?;
                replace_table_slots(row, t.start, t.ncols, latest)?;
                ex.refresh_system_columns(row, t.td.oid, rowid, &t.system)?;
                changed = true;
            }
            RowLock::NotAvailable => match wait {
                LockWait::SkipLocked => return Ok(false),
                LockWait::NoWait | LockWait::Block => return Err(row_lock_not_available(&td.name)),
            },
        }
    }
    if changed {
        for qual in quals {
            if !eval_qual(ex, qual, row)? {
                return Ok(false);
            }
        }
    }
    Ok(true)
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

/// The table and row id of the row of `t` in `row`. The table is a member of the tree of `t` if that has members.
fn identity_of(row: &[Datum], t: &LockTargetRt) -> Result<Option<(Oid, u64)>> {
    row_identity(row, Some(t.rowid_slot as u32), t.td.oid)
}

/// Overwrite the `ncols` slots starting at `start` with the latest committed image of the table
/// (EvalPlanQual lite). The rowid slot is untouched.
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

/// 40001 raised when a join row has a concurrently changed target (module docs; PG would re-run
/// the join, which is a documented v1 gap).
fn concurrent_update_error() -> PgError {
    PgError::new(SqlState::SERIALIZATION_FAILURE, "could not serialize access due to concurrent update")
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(row_identity(&row, Some(1), 7).unwrap(), None);
    }

    #[test]
    fn ctid_slot_gives_the_row_id() {
        let row = vec![Datum::Int4(1), pgarbor_types::tid::from_rowid(1000).unwrap()];
        assert_eq!(row_identity(&row, Some(1), 7).unwrap(), Some((7, 1000)));
    }

    #[test]
    fn bad_rowid_slots_are_internal_errors() {
        let row = vec![Datum::Int4(1), Datum::Text("x".to_string())];
        assert_eq!(row_identity(&row, Some(1), 7).unwrap_err().sqlstate, SqlState::INTERNAL_ERROR);
        assert_eq!(row_identity(&row, Some(5), 7).unwrap_err().sqlstate, SqlState::INTERNAL_ERROR);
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
    fn concurrent_update_is_40001() {
        let e = concurrent_update_error();
        assert_eq!(e.sqlstate, SqlState::SERIALIZATION_FAILURE);
        assert_eq!(e.message, "could not serialize access due to concurrent update");
    }

    #[test]
    fn nowait_message_is_pg_exact() {
        let e = row_lock_not_available("t");
        assert_eq!(e.sqlstate, SqlState::LOCK_NOT_AVAILABLE);
        assert_eq!(e.message, "could not obtain lock on row in relation \"t\"");
    }
}
