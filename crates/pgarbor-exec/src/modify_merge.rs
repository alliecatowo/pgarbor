//! MERGE execution and READ COMMITTED EvalPlanQual target locking for [`super`].

use std::collections::HashSet;

use pgarbor_catalog::model::TriggerEvent;
use pgarbor_common::{PgError, Result};
use pgarbor_core::locks::LockMode;
use pgarbor_core::WaitPolicy;
use pgarbor_plan::plan::{InsertSpec, MergePlanActionKind, MergeSpec, ModifyTarget, UpdateSpec};
use pgarbor_sql::ir::{BoundExpr, MergeMatchKind};
use pgarbor_types::Datum;

use crate::dml_conflict::ConflictState;
use crate::dml_delete;
use crate::dml_insert;
use crate::dml_update;
use crate::error;
use crate::eval;
use crate::rowstore::{self, RowLock};
use crate::rowver::Version;
use crate::runtime::{Executor, Row, RowSource};
use crate::tabledesc::TableDesc;

use super::helpers::{check_moved_system, check_routed_system, mark_modified};

/// 21000 for a MERGE that updates or deletes the same target row twice (PG `ExecMergeMatched`).
pub(crate) fn merge_twice() -> PgError {
    PgError::new(pgarbor_common::SqlState::CARDINALITY_VIOLATION, "MERGE command cannot affect row a second time")
        .with_hint("Ensure that not more than one source row matches any one target row.")
}

/// Places in the counts [`run_merge`] returns.
const INSERTED: usize = 0;
const UPDATED: usize = 1;
const DELETED: usize = 2;

enum MergeFlow {
    Done,
    Restart(Row),
    Unjoined(Row),
}

struct RowTarget<'a> {
    input_row: &'a [Datum],
    member: pgarbor_common::Oid,
    rowid: Option<u64>,
    has_source: bool,
}

/// Plan, target, and RETURNING configuration for [`run_merge`].
pub(super) struct MergeConfig<'a> {
    pub(super) td: &'a TableDesc,
    pub(super) target: &'a ModifyTarget,
    pub(super) spec: &'a MergeSpec,
    pub(super) rowid_slot: Option<u32>,
    pub(super) target_system: &'a [(u32, i16)],
    pub(super) returning_system: &'a [i16],
    pub(super) returning_routed_system: bool,
    pub(super) returning_routed_old_system: bool,
    pub(super) want_returning: bool,
}

struct MergeEnv<'a> {
    td: &'a TableDesc,
    target: &'a ModifyTarget,
    spec: &'a MergeSpec,
    rowid_slot: Option<u32>,
    target_system: &'a [(u32, i16)],
    returning_system: &'a [i16],
    returning_routed_system: bool,
    returning_routed_old_system: bool,
    want_returning: bool,
    ncols: usize,
    nulls: Vec<Datum>,
    touched: HashSet<(pgarbor_common::Oid, u64)>,
    conflict: ConflictState,
    count: [u64; 3],
    kept: &'a mut Vec<Row>,
}

impl<'a> MergeEnv<'a> {
    fn view_row(&self, input: &[Datum]) -> Result<Vec<Datum>> {
        self.spec
            .target_slots
            .iter()
            .map(|slot| slot.and_then(|s| input.get(s as usize)).cloned())
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| PgError::internal("MERGE input lacks a view column"))
    }

    fn ret_row(&self, image: &[Datum], old: &[Datum], new: &[Datum], input: &[Datum], action: &str, table: pgarbor_common::Oid) -> Row {
        let mut r: Row = Vec::with_capacity(3 * self.ncols + input.len() + 3);
        r.extend_from_slice(image);
        r.extend_from_slice(old);
        r.extend_from_slice(new);
        r.extend_from_slice(input);
        r.push(Datum::Text(action.to_string()));
        for absent in [action == "INSERT", action == "DELETE"] {
            r.push(if absent { Datum::Null } else { Datum::Oid(table) });
        }
        r
    }

    // RETURNING also ends with the system columns of the row shown, of the old and of the new one.
    fn with_system(&self, ex: &Executor, mut r: Row) -> Result<Row> {
        for which in [ex.shown_version(), Version::Old, Version::New] {
            ex.push_changed_columns(&mut r, which, self.returning_system)?;
        }
        Ok(r)
    }

    fn push_returning(&mut self, ex: &Executor, r: Row) -> Result<()> {
        let r = self.with_system(ex, r)?;
        self.kept.push(r);
        Ok(())
    }

    fn run_view_update(&mut self, ex: &mut Executor, u: &UpdateSpec, input_row: &[Datum]) -> Result<()> {
        let old = self.view_row(input_row)?;
        let new = dml_update::build_new_row(ex, self.td, self.target, u, &old, input_row)?;
        if let Some(image) = crate::triggers::instead_of_row(ex.cx, self.td, Some(&old), Some(new))? {
            crate::constraints::check_rls_wco(ex, self.td, &image, pgarbor_sql::ir::WcoKind::ViewCheck)?;
            self.count[UPDATED] += 1;
            ex.cx.stmt.rows_modified += 1;
            if self.want_returning {
                let r = self.ret_row(&image, &old, &image, input_row, "UPDATE", self.td.oid);
                self.push_returning(ex, r)?;
            }
        }
        Ok(())
    }

    fn run_view_delete(&mut self, ex: &mut Executor, input_row: &[Datum]) -> Result<()> {
        let old = self.view_row(input_row)?;
        if crate::triggers::instead_of_row(ex.cx, self.td, Some(&old), None)?.is_some() {
            self.count[DELETED] += 1;
            ex.cx.stmt.rows_modified += 1;
            if self.want_returning {
                let r = self.ret_row(&old, &old, &self.nulls, input_row, "DELETE", self.td.oid);
                self.push_returning(ex, r)?;
            }
        }
        Ok(())
    }

    fn run_update(
        &mut self,
        ex: &mut Executor,
        u: &UpdateSpec,
        rt: RowTarget<'_>,
        pinned: &mut Option<(LockMode, Vec<Datum>)>,
    ) -> Result<MergeFlow> {
        let rowid = rt.rowid.ok_or_else(|| PgError::internal("MERGE UPDATE without a target row"))?;
        // As in PostgreSQL, a row this statement already wrote (a CTE) is an error too.
        if self.touched.contains(&(rt.member, rowid)) || ex.rt.modified_rows.contains_key(&(rt.member, rowid)) {
            return Err(merge_twice());
        }
        if rt.member != self.td.oid {
            let mtd = crate::tabledesc::table_desc(&*ex.cx, rt.member)?;
            rowstore::check_not_self_modified(ex, rt.member, rowid, "updated")?;
            let mode = dml_update::member_lock_mode(ex, self.td, &mtd, self.target, u, None)?;
            let old = match self.lock_merge_target(ex, &mtd, &rt, rowid, mode, pinned)? {
                TargetLock::Current(img) => img,
                TargetLock::Restart(next) => return Ok(MergeFlow::Restart(next)),
                TargetLock::Unjoined(latest) => return Ok(MergeFlow::Unjoined(latest)),
            };
            self.touched.insert((rt.member, rowid));
            let wco = Some(pgarbor_sql::ir::WcoKind::RlsMergeUpdate);
            let locked = crate::dml_inherit::LockedMemberRow { mtd: &mtd, rowid, old_member: old, old_policy: wco };
            if let Some((_, old, stored_in, new_row)) = crate::dml_inherit::update_locked_member(ex, self.td, self.target, u, rt.input_row, locked)? {
                self.count[UPDATED] += 1;
                crate::triggers::record_change(ex.cx, self.td, TriggerEvent::Update, Some(&old), Some(&new_row));
                mark_modified(ex, rt.member, rowid)?;
                if self.want_returning {
                    check_moved_system(ex, self.td.oid, rt.member, stored_in, self.returning_routed_system, self.returning_routed_old_system)?;
                    let r = self.ret_row(&new_row, &old, &new_row, rt.input_row, "UPDATE", stored_in);
                    self.push_returning(ex, r)?;
                }
            }
            return Ok(MergeFlow::Done);
        }
        // PG `GetTupleForTrigger` always says "updated".
        let change = if crate::triggers::has_row_before(ex.cx, self.td.oid, TriggerEvent::Update) { "updated" } else { "updated or deleted" };
        rowstore::check_not_self_modified(ex, self.td.oid, rowid, change)?;
        let mode = dml_update::update_lock_mode(ex, self.td, self.target, u, None)?;
        let old = match self.lock_merge_target(ex, self.td, &rt, rowid, mode, pinned)? {
            TargetLock::Current(img) => img,
            TargetLock::Restart(next) => return Ok(MergeFlow::Restart(next)),
            TargetLock::Unjoined(latest) => return Ok(MergeFlow::Unjoined(latest)),
        };
        self.touched.insert((rt.member, rowid));
        crate::constraints::check_rls_wco(ex, self.td, &old, pgarbor_sql::ir::WcoKind::RlsMergeUpdate)?;
        let locked = dml_update::LockedRow { rowid, old_row: old.clone(), change: "updated or deleted" };
        if let Some((stored, new_row)) = dml_update::update_locked(ex, self.td, self.target, u, rt.input_row, locked)? {
            self.count[UPDATED] += 1;
            crate::triggers::record_change(ex.cx, self.td, TriggerEvent::Update, Some(&stored), Some(&new_row));
            mark_modified(ex, rt.member, rowid)?;
            if self.want_returning {
                let r = self.ret_row(&new_row, &old, &new_row, rt.input_row, "UPDATE", self.td.oid);
                self.push_returning(ex, r)?;
            }
        }
        Ok(MergeFlow::Done)
    }

    fn run_delete(
        &mut self,
        ex: &mut Executor,
        rt: RowTarget<'_>,
        pinned: &mut Option<(LockMode, Vec<Datum>)>,
    ) -> Result<MergeFlow> {
        let rowid = rt.rowid.ok_or_else(|| PgError::internal("MERGE DELETE without a target row"))?;
        if self.touched.contains(&(rt.member, rowid)) || ex.rt.modified_rows.contains_key(&(rt.member, rowid)) {
            return Err(merge_twice());
        }
        if rt.member != self.td.oid {
            let mtd = crate::tabledesc::table_desc(&*ex.cx, rt.member)?;
            dml_delete::check_before_delete(ex, &mtd, rowid, "deleted")?;
            let old = match self.lock_merge_target(ex, &mtd, &rt, rowid, LockMode::ForUpdate, pinned)? {
                TargetLock::Current(img) => img,
                TargetLock::Restart(next) => return Ok(MergeFlow::Restart(next)),
                TargetLock::Unjoined(latest) => return Ok(MergeFlow::Unjoined(latest)),
            };
            self.touched.insert((rt.member, rowid));
            let wco = Some(pgarbor_sql::ir::WcoKind::RlsMergeDelete);
            if let Some((_, old)) = crate::dml_inherit::delete_locked_member(ex, self.td, &mtd, rowid, &old, wco)? {
                self.count[DELETED] += 1;
                crate::triggers::record_change(ex.cx, self.td, TriggerEvent::Delete, Some(&old), None);
                mark_modified(ex, rt.member, rowid)?;
                if self.want_returning {
                    let r = self.ret_row(&old, &old, &self.nulls, rt.input_row, "DELETE", rt.member);
                    self.push_returning(ex, r)?;
                }
            }
            return Ok(MergeFlow::Done);
        }
        dml_delete::check_before_delete(ex, self.td, rowid, "updated or deleted")?;
        let existing = match self.lock_merge_target(ex, self.td, &rt, rowid, LockMode::ForUpdate, pinned)? {
            TargetLock::Current(img) => img,
            TargetLock::Restart(next) => return Ok(MergeFlow::Restart(next)),
            TargetLock::Unjoined(latest) => return Ok(MergeFlow::Unjoined(latest)),
        };
        self.touched.insert((rt.member, rowid));
        crate::constraints::check_rls_wco(ex, self.td, &existing, pgarbor_sql::ir::WcoKind::RlsMergeDelete)?;
        if dml_delete::apply_delete(ex, self.td, rowid, &existing, "updated or deleted")? {
            self.count[DELETED] += 1;
            crate::triggers::record_change(ex.cx, self.td, TriggerEvent::Delete, Some(&existing), None);
            mark_modified(ex, rt.member, rowid)?;
            if self.want_returning {
                let r = self.ret_row(&existing, &existing, &self.nulls, rt.input_row, "DELETE", self.td.oid);
                self.push_returning(ex, r)?;
            }
        }
        Ok(MergeFlow::Done)
    }

    fn run_insert(&mut self, ex: &mut Executor, values: &[BoundExpr], ins: &InsertSpec, input_row: &[Datum]) -> Result<()> {
        let vals = eval::eval_exprs(ex, values, input_row)?;
        if let Some(inserted) = dml_insert::insert_input_row(ex, self.td, ins, &vals, &mut self.conflict)? {
            self.count[INSERTED] += 1;
            crate::triggers::record_change(ex.cx, self.td, TriggerEvent::Insert, None, Some(&inserted.row));
            if self.want_returning {
                if self.returning_routed_system {
                    check_routed_system(ex, self.td.oid, inserted.table)?;
                }
                let r = self.ret_row(&inserted.row, &self.nulls, &inserted.row, input_row, "INSERT", inserted.table);
                self.push_returning(ex, r)?;
            }
        }
        Ok(())
    }
}

/// MERGE: classify each joined input row, run the first applicable WHEN action (plan.rs `MergeSpec`).
/// Returns the numbers of rows inserted, updated and deleted; RETURNING input rows go to `kept`.
///
/// READ COMMITTED EvalPlanQual (see [`MergeEnv::lock_merge_target`]): when a concurrent transaction
/// deleted the target row, its source row is re-classified as NOT MATCHED BY TARGET; when it updated
/// the row and the join condition still holds on the latest version, the WHEN clauses run again over
/// that version.
pub(super) fn run_merge(
    ex: &mut Executor,
    cfg: MergeConfig<'_>,
    input_rows: Vec<Row>,
    mut pull_from: Option<&mut Box<dyn RowSource>>,
    kept: &mut Vec<Row>,
    ticks: &mut u32,
) -> Result<([u64; 3], u64, u64)> {
    let MergeConfig {
        td,
        target,
        spec,
        rowid_slot,
        target_system,
        returning_system,
        returning_routed_system,
        returning_routed_old_system,
        want_returning,
    } = cfg;
    let ncols = td.ncols();
    let marker = spec.source_marker_slot as usize;
    let mut split = 0u64;
    let mut input_count = 0u64;
    let both = [MergeMatchKind::NotMatchedBySource, MergeMatchKind::NotMatchedByTarget]
        .iter()
        .all(|kind| spec.actions.iter().any(|a| a.match_kind == *kind));
    // A view's rows have no rowid; its INSTEAD OF triggers carry out the changes, however often a row
    // is matched.
    let view = td.kind == pgarbor_catalog::model::RelKind::View;
    let mut env = MergeEnv {
        td,
        target,
        spec,
        rowid_slot,
        target_system,
        returning_system,
        returning_routed_system,
        returning_routed_old_system,
        want_returning,
        ncols,
        nulls: vec![Datum::Null; ncols],
        touched: HashSet::new(),
        conflict: ConflictState::default(),
        count: [0u64; 3],
        kept,
    };
    let mut input_iter = input_rows.into_iter();
    loop {
        let source_row = match pull_from.as_deref_mut() {
            Some(src) => match src.next(ex)? {
                Some(row) => row,
                None => break,
            },
            None => match input_iter.next() {
                Some(row) => row,
                None => break,
            },
        };
        input_count += 1;
        ex.tick(ticks)?;
        ex.rt.versions.next_change();
        // Set when EvalPlanQual restarts this input row with the latest target image.
        let mut restarted: Option<Row> = None;
        // The latest target image once this input row's target row has been locked by a restart path,
        // with the strongest mode it was locked in.
        let mut pinned: Option<(LockMode, Vec<Datum>)> = None;
        // Set once a concurrent update made the target row stop joining this source row.
        let mut unjoined = false;
        'row: loop {
            let input_row: &[Datum] = restarted.as_deref().unwrap_or(&source_row);
            // A row of an inheritance child is identified by its relation as well as its rowid.
            let identity = match rowid_slot.and_then(|s| input_row.get(s as usize)) {
                Some(marker) if view => (!marker.is_null()).then_some((td.oid, 0)),
                Some(Datum::Record(_)) => crate::dml_inherit::row_identity(input_row, rowid_slot, td.oid)?,
                _ => rowid_of(input_row, rowid_slot)?.map(|rowid| (td.oid, rowid)),
            };
            let rowid = identity.map(|(_, rowid)| rowid);
            let member = identity.map_or(td.oid, |(member, _)| member);
            let has_source = input_row.get(marker).is_some_and(|d| !d.is_null());
            let kind = match (rowid.is_some(), has_source) {
                (true, true) if !unjoined => MergeMatchKind::Matched,
                (true, true) => MergeMatchKind::NotMatchedBySource,
                (true, false) => MergeMatchKind::NotMatchedBySource,
                (false, true) => MergeMatchKind::NotMatchedByTarget,
                (false, false) => break 'row,
            };
            for a in spec.actions.iter().filter(|a| a.match_kind == kind) {
                if let Some(c) = &a.condition
                    && !eval::eval_qual(ex, c, input_row)? {
                        continue;
                    }
                let flow = match &a.kind {
                    MergePlanActionKind::DoNothing => MergeFlow::Done,
                    MergePlanActionKind::Update(u) if view => {
                        env.run_view_update(ex, u, input_row)?;
                        MergeFlow::Done
                    }
                    MergePlanActionKind::Delete if view => {
                        env.run_view_delete(ex, input_row)?;
                        MergeFlow::Done
                    }
                    MergePlanActionKind::Update(u) => {
                        env.run_update(ex, u, RowTarget { input_row, member, rowid, has_source }, &mut pinned)?
                    }
                    MergePlanActionKind::Delete => {
                        env.run_delete(ex, RowTarget { input_row, member, rowid, has_source }, &mut pinned)?
                    }
                    MergePlanActionKind::Insert { values, spec: ins } => {
                        env.run_insert(ex, values, ins, input_row)?;
                        MergeFlow::Done
                    }
                };
                match flow {
                    MergeFlow::Done => break 'row,
                    MergeFlow::Restart(next) => {
                        restarted = Some(next);
                        continue 'row;
                    }
                    MergeFlow::Unjoined(latest) => {
                        restarted = Some(latest);
                        unjoined = true;
                        continue 'row;
                    }
                }
            }
            break 'row;
        }
        // PG `ExecMerge`: after the target row's NOT MATCHED BY SOURCE action, the source row is
        // NOT MATCHED BY TARGET.
        if unjoined {
            split += u64::from(both);
            let input_row = null_target(spec, rowid_slot, target_system, restarted.as_deref().unwrap_or(&source_row))?;
            for a in spec.actions.iter().filter(|a| a.match_kind == MergeMatchKind::NotMatchedByTarget) {
                if let Some(c) = &a.condition
                    && !eval::eval_qual(ex, c, &input_row)? {
                        continue;
                    }
                if let MergePlanActionKind::Insert { values, spec: ins } = &a.kind {
                    env.run_insert(ex, values, ins, &input_row)?;
                }
                break;
            }
        }
    }
    Ok((env.count, split, input_count))
}

/// What a MERGE action does with its target row after locking it (EvalPlanQual).
enum TargetLock {
    /// Locked; the image the action works on.
    Current(Vec<Datum>),
    /// Run this input row again from the start (the target changed or vanished).
    Restart(Row),
    /// Locked, but the latest target version (in this input row) no longer joins the source row.
    Unjoined(Row),
}

impl<'a> MergeEnv<'a> {
    /// Lock the target row `rowid`, which is in `mtd` (`td` or a member of it), for a WHEN action and classify the outcome under READ COMMITTED.
    /// Images are in the layout of `mtd`, input rows in that of `td`. `pinned` holds the latest image once a restart has locked the row, so that lock is not taken again;
    /// an action that needs a stronger one (a DELETE after a non-key UPDATE) still upgrades it.
    /// REPEATABLE READ / SERIALIZABLE raise the 40001 error inside `lock_row`.
    fn lock_merge_target(
        &self,
        ex: &mut Executor,
        mtd: &TableDesc,
        rt: &RowTarget<'_>,
        rowid: u64,
        mode: LockMode,
        pinned: &mut Option<(LockMode, Vec<Datum>)>,
    ) -> Result<TargetLock> {
        if let Some((_, img)) = pinned.as_ref().filter(|(held, _)| *held >= mode) {
            return Ok(TargetLock::Current(img.clone()));
        }
        match rowstore::lock_row(ex, mtd, rowid, mode, WaitPolicy::Block)? {
            RowLock::Current(img) => Ok(TargetLock::Current(img)),
            RowLock::NotAvailable => Err(error::row_lock_not_available(&mtd.name)),
            // Deleted concurrently: the source row is NOT MATCHED BY TARGET (PG `TM_Deleted`).
            RowLock::Gone => {
                rowstore::check_not_moved(ex, mtd.oid, rowid)?;
                Ok(TargetLock::Restart(null_target(self.spec, self.rowid_slot, self.target_system, rt.input_row)?))
            }
            RowLock::Changed(latest) => {
                if latest.len() != mtd.ncols() {
                    return Err(PgError::internal(format!(
                        "latest image of row {rowid} has {} values, table {} has {} attributes",
                        latest.len(),
                        mtd.name,
                        mtd.ncols()
                    )));
                }
                let shown = crate::partition::convert_row(mtd, self.td, &latest);
                let mut row = rt.input_row.to_vec();
                for (attnum, slot) in self.spec.target_slots.iter().enumerate() {
                    if let Some(slot) = slot {
                        *input_slot_mut(&mut row, *slot)? = shown.get(attnum).cloned().unwrap_or(Datum::Null);
                    }
                }
                rowstore::mark_locked(ex, mtd.oid, rowid, mode)?;
                ex.refresh_system_columns(&mut row, mtd.oid, rowid, self.target_system)?;
                // A matched source row must still join the latest version; an absent source has no join to re-check.
                if rt.has_source
                    && let Some(on) = &self.spec.on_condition
                        && !eval::eval_qual(ex, on, &row)? {
                            *pinned = Some((mode, latest));
                            return Ok(TargetLock::Unjoined(row));
                        }
                *pinned = Some((mode, latest));
                Ok(TargetLock::Restart(row))
            }
        }
    }
}

/// `input_row` without its target row: what a source row NOT MATCHED BY TARGET looks like.
fn null_target(spec: &MergeSpec, rowid_slot: Option<u32>, target_system: &[(u32, i16)], input_row: &[Datum]) -> Result<Row> {
    let mut row = input_row.to_vec();
    let system = target_system.iter().map(|(slot, _)| slot);
    for slot in rowid_slot.iter().chain(spec.target_slots.iter().flatten()).chain(system) {
        *input_slot_mut(&mut row, *slot)? = Datum::Null;
    }
    Ok(row)
}

/// Mutable input slot `slot`, or an internal error when the planner's slot is out of range.
pub(super) fn input_slot_mut(row: &mut Row, slot: u32) -> Result<&mut Datum> {
    row.get_mut(slot as usize).ok_or_else(|| PgError::internal("MERGE input row is shorter than its layout"))
}

/// Target rowid of an input row: `Ok(None)` for a NULL rowid slot (no target row).
pub(super) fn rowid_of(input: &[Datum], slot: Option<u32>) -> Result<Option<u64>> {
    let slot = match slot {
        Some(s) => s as usize,
        None => return Err(PgError::internal("ModifyTable: missing rowid slot")),
    };
    match input.get(slot) {
        Some(d @ Datum::Int8(_)) => Ok(Some(pgarbor_types::tid::to_rowid(d)?)),
        Some(Datum::Null) => Ok(None),
        Some(_) => Err(PgError::internal("ModifyTable: rowid slot is not a tid")),
        None => Err(PgError::internal("ModifyTable: rowid slot out of range")),
    }
}
