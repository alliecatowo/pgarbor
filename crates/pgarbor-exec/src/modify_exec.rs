//! Execution loop, row application, bulk delete, and RETURNING helpers for [`super`].

use pgarbor_catalog::model::{RelKind, TriggerEvent};
use pgarbor_common::{PgError, Result};
use pgarbor_core::locks::LockMode;
use pgarbor_core::WaitPolicy;
use pgarbor_plan::explain_fmt::MergeTuples;
use pgarbor_plan::plan::{ConflictPlanAction, InsertSpec, MergePlanActionKind, ModifyOp, UpdateSpec};
use pgarbor_types::Datum;

use crate::dml_conflict::ConflictState;
use crate::dml_delete;
use crate::dml_insert;
use crate::dml_update;
use crate::error;
use crate::eval;
use crate::rowver::Version;
use crate::runtime::{Executor, Row};
use crate::tabledesc::{table_desc, TableDesc};

use super::merge::{run_merge, MergeConfig};
use super::{should_pull_input, EventOrder, ModifyTableOp, Progress, SmallSeen, StatementEvents};

impl ModifyTableOp {
    /// The events whose statement triggers this command fires, in BEFORE order (AFTER is reversed),
    /// with the columns each UPDATE assigns.
    fn statement_events(&self) -> Result<StatementEvents> {
        let mut events = StatementEvents::default();
        match self.op {
            ModifyOp::Insert => {
                events.push(TriggerEvent::Insert, Vec::new());
                let conflict = self.insert.as_ref().and_then(|s| s.on_conflict.as_ref());
                if let Some(ConflictPlanAction::DoUpdate { assignments, .. }) = conflict.map(|c| &c.action) {
                    events.push(TriggerEvent::Update, assignments.iter().map(|(a, _)| *a).collect());
                }
            }
            ModifyOp::Update => {
                let updated = self.update.as_ref().map(dml_update::trigger_columns).unwrap_or_default();
                events.push(TriggerEvent::Update, updated);
            }
            ModifyOp::Delete => events.push(TriggerEvent::Delete, Vec::new()),
            ModifyOp::Merge => {
                // PG fires one statement trigger per kind of WHEN action the MERGE contains, whether or
                // not any row matches, in INSERT, UPDATE, DELETE order. DO NOTHING fires nothing.
                let spec = self.merge.as_ref().ok_or_else(|| PgError::internal("MERGE ModifyTable without a merge spec"))?;
                let (mut has_insert, mut has_delete, mut has_update) = (false, false, false);
                let mut updated: Vec<i16> = Vec::new();
                for action in &spec.actions {
                    match &action.kind {
                        MergePlanActionKind::Insert { .. } => has_insert = true,
                        MergePlanActionKind::Delete => has_delete = true,
                        MergePlanActionKind::Update(u) => {
                            has_update = true;
                            for attnum in dml_update::trigger_columns(u) {
                                if !updated.contains(&attnum) {
                                    updated.push(attnum);
                                }
                            }
                        }
                        MergePlanActionKind::DoNothing => {}
                    }
                }
                if has_insert {
                    events.push(TriggerEvent::Insert, Vec::new());
                }
                if has_update {
                    events.push(TriggerEvent::Update, updated);
                }
                if has_delete {
                    events.push(TriggerEvent::Delete, Vec::new());
                }
            }
        }
        Ok(events)
    }

    /// Attempt an O(log N) table-wide bulk DELETE via `RangeDelete` without decoding tuples or
    /// materializing `Vec<Row>`. Returns `Ok(None)` when any precondition fails.
    fn try_bulk_delete(&self, ex: &mut Executor, td: &TableDesc) -> Result<Option<u64>> {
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

    /// Lock the target, drain the input, apply every row and evaluate RETURNING into `queue` (module docs, steps 1-4).
    /// Lock, fire the BEFORE STATEMENT triggers and read the input. MERGE also runs here.
    fn start(&mut self, ex: &mut Executor) -> Result<()> {
        // PG takes the command id when the statement starts, before its triggers.
        ex.output_command()?;
        let oid = self.target.table.oid;
        let locked = ex.txn().lock_relation(oid, LockMode::RowExclusive, WaitPolicy::Block)?;
        if !locked {
            return Err(error::relation_lock_not_available(&self.target.table.name));
        }
        ex.rt.target_locks.push((oid, LockMode::RowExclusive));
        let td = table_desc(&*ex.cx, oid)?;

        let events = self.statement_events()?;
        for (event, updated) in events.as_slice() {
            crate::triggers::before_statement_once(ex.cx, oid, *event, updated)?;
        }

        if let Some(count) = self.try_bulk_delete(ex, &td)? {
            let p = Progress {
                td,
                events,
                input_rows: Vec::new().into_iter(),
                count,
                seen: SmallSeen::default(),
                conflict: ConflictState::default(),
                delete_cache: None,
                ticks: 0,
                order: None,
                pull: false,
            };
            self.finish(ex, &p)?;
            return Ok(());
        }

        // Halloween protection: nothing is written before the whole input has been read.
        let mut ticks: u32 = 0;
        let queued = ex.cx.stmt.after.len();
        let mut marks = Vec::new();
        // PG changes each row as it is read, so what the query says or waits for while reading one
        // row comes between the changes of its neighbors. A read view (there is one when functions
        // or subqueries could tell) keeps the scan from seeing those changes; without one the input
        // is read first.
        let (mut input_rows, pull) = match self.const_values.take() {
            Some(rows) => {
                if rows.len() >= 1024 {
                    ex.check_interrupts()?;
                }
                (rows, false)
            }
            None => {
                let pull = should_pull_input(self.op, self.streaming, ex.cx.stmt.view.is_some(), td.kind);
                let mut input_rows: Vec<Row> = Vec::new();
                if !pull {
                    let input = self
                        .input
                        .as_mut()
                        .ok_or_else(|| PgError::internal("ModifyTable missing input operator"))?;
                    while let Some(row) = input.next(ex)? {
                        ex.tick(&mut ticks)?;
                        let after_len = ex.cx.stmt.after.len();
                        if !marks.is_empty() || after_len > queued {
                            if marks.is_empty() {
                                marks.resize(input_rows.len(), queued);
                            }
                            marks.push(after_len);
                        }
                        input_rows.push(row);
                    }
                }
                (input_rows, pull)
            }
        };
        let order = (ex.cx.stmt.after.len() > queued).then(|| {
            if marks.len() < input_rows.len() {
                marks.resize(input_rows.len(), queued);
            }
            EventOrder { marks: marks.into_iter(), moved: 0 }
        });

        if self.op == ModifyOp::Insert
            && !pull
            && order.is_none()
            && let Some(spec) = &self.insert
            && dml_insert::can_bulk_insert(
                ex,
                &td,
                spec,
                self.returning.is_empty(),
                self.carried.is_empty(),
                self.target.wco.is_empty(),
            )?
            && let Some(count) = dml_insert::insert_rows_bulk(ex, &td, spec, &mut input_rows)?
        {
            let p = Progress {
                td,
                events,
                input_rows: Vec::new().into_iter(),
                count,
                seen: SmallSeen::default(),
                conflict: ConflictState::default(),
                delete_cache: None,
                ticks,
                order: None,
                pull: false,
            };
            self.finish(ex, &p)?;
            return Ok(());
        }

        let delete_cache = if self.op == ModifyOp::Delete && td.kind == pgarbor_catalog::model::RelKind::Table {
            Some(dml_delete::DeleteCache::new(ex, &td)?)
        } else {
            None
        };
        let mut p = Progress {
            td,
            events,
            input_rows: Vec::new().into_iter(),
            count: 0,
            seen: SmallSeen::default(),
            conflict: ConflictState::default(),
            delete_cache,
            ticks,
            order,
            pull,
        };
        if self.op == ModifyOp::Merge {
            let spec = self.merge.as_ref().ok_or_else(|| PgError::internal("MERGE ModifyTable without a merge spec"))?;
            let want_returning = !self.returning.is_empty();
            let mut kept: Vec<Row> = Vec::new();
            let pull_from = if pull {
                Some(self.input.as_mut().ok_or_else(|| PgError::internal("ModifyTable missing input operator"))?)
            } else {
                None
            };
            let cfg = MergeConfig {
                td: &p.td,
                target: &self.target,
                spec,
                rowid_slot: self.rowid_slot,
                target_system: &self.policy.system,
                returning_system: &self.returning_system,
                returning_routed_system: self.returning_routed_system,
                returning_routed_old_system: self.returning_routed_old_system,
                want_returning,
            };
            let (done, split, input_count) = run_merge(ex, cfg, input_rows, pull_from, &mut kept, &mut p.ticks)?;
            p.count = done.iter().sum();
            let [inserted, updated, deleted] = done;
            let skipped = (input_count + split).saturating_sub(p.count);
            self.merge_tuples = Some(MergeTuples { inserted, updated, deleted, skipped, split });
            self.finish(ex, &p)?;
            for row in &kept {
                ex.tick(&mut p.ticks)?;
                let out = eval::eval_exprs(ex, &self.returning, row)?;
                self.queue.push_back(out);
            }
        } else {
            p.input_rows = input_rows.into_iter();
            self.progress = Some(p);
        }
        Ok(())
    }

    /// Apply one input row; `Some` is the input of its RETURNING row.
    fn apply(&self, ex: &mut Executor, p: &mut Progress, input_row: &Row) -> Result<Option<Row>> {
        ex.rt.versions.next_change();
        let oid = self.target.table.oid;
        let want_returning = !self.returning.is_empty();
        let extra_from = self.returning_extra_from.map(|v| v as usize);
        if p.td.kind == pgarbor_catalog::model::RelKind::View && matches!(self.op, ModifyOp::Update | ModifyOp::Delete) {
            return self.apply_to_view(ex, p, input_row);
        }
        match self.op {
            ModifyOp::Merge => Err(PgError::internal("MERGE runs as a whole")),
            ModifyOp::Insert => {
                let spec = self
                    .insert
                    .as_ref()
                    .ok_or_else(|| PgError::internal("INSERT ModifyTable without an insert spec"))?;
                    ex.rt.carried.clear();
                    for &(slot, attnum) in &self.carried {
                        let value = spec.columns.iter().position(|c| *c == attnum).and_then(|i| input_row.get(i));
                        if let Some(method) = input_row.get(slot) {
                            crate::carried::note(&mut ex.rt.carried, &p.td, attnum, value, method);
                        }
                    }
                    let supplied = self.carried.first().and_then(|(first, _)| input_row.get(..*first)).unwrap_or(input_row);
                    if let Some(inserted) =
                        dml_insert::insert_input_row(ex, &p.td, spec, supplied, &mut p.conflict)?
                    {
                        p.count += 1;
                        let event = if inserted.old.is_some() { TriggerEvent::Update } else { TriggerEvent::Insert };
                        crate::triggers::record_change(ex.cx, &p.td, event, inserted.old.as_deref(), Some(&inserted.row));
                        if inserted.old.is_some() {
                            // Another part of the statement must not write the updated row again.
                            mark_modified(ex, inserted.table, inserted.rowid)?;
                        }
                        if want_returning {
                            let image = if self.returning_versions { inserted.row.clone() } else { Vec::new() };
                            let mut r = returning_input(inserted.row, input_row, extra_from);
                            let old = inserted.old.as_deref().map(|row| (row, inserted.table));
                            let new = Some((image.as_slice(), inserted.table));
                            self.finish_returning(ex, &mut r, inserted.table, Version::New, old, new)?;
                            return Ok(Some(r));
                        }
                    }
                Ok(None)
            }
            ModifyOp::Update => {
                let spec = self
                    .update
                    .as_ref()
                    .ok_or_else(|| PgError::internal("UPDATE ModifyTable without an update spec"))?;
                    let (member, rowid) = match crate::dml_inherit::row_identity(input_row, self.rowid_slot, oid)? {
                        Some(id) => id,
                        None => return Ok(None),
                    };
                    // First match wins: a target row matched by several input rows is updated once.
                    if !p.seen.insert((member, rowid)) || written_by_statement(ex, member, rowid, "updated")? {
                        return Ok(None);
                    }
                    let updated = if member == oid {
                        dml_update::update_one(ex, &p.td, &self.target, spec, &self.policy, input_row, rowid)?
                            .map(|(old, new)| (oid, old, oid, new))
                    } else {
                        let target_row = crate::dml_inherit::MemberRow { member, rowid };
                        crate::dml_inherit::update_member(ex, &p.td, &self.target, spec, &self.policy, input_row, target_row)?
                    };
                    if let Some((was_in, old_row, stored_in, new_row)) = updated
                    {
                        p.count += 1;
                        crate::triggers::record_change(ex.cx, &p.td, TriggerEvent::Update, Some(&old_row), Some(&new_row));
                        mark_modified(ex, member, rowid)?;
                        if want_returning {
                            let image = if self.returning_versions { new_row.clone() } else { Vec::new() };
                            let mut r = returning_input(new_row, input_row, extra_from);
                            let (old, new) = (Some((old_row.as_slice(), was_in)), Some((image.as_slice(), stored_in)));
                            self.finish_returning(ex, &mut r, stored_in, Version::New, old, new)?;
                            return Ok(Some(r));
                        }
                    }
                Ok(None)
            }
            ModifyOp::Delete => {
                    let (member, rowid) = match crate::dml_inherit::row_identity(input_row, self.rowid_slot, oid)? {
                        Some(id) => id,
                        None => return Ok(None),
                    };
                    if !p.seen.insert((member, rowid)) || written_by_statement(ex, member, rowid, "deleted")? {
                        return Ok(None);
                    }
                    let deleted = if member == oid {
                        match &p.delete_cache {
                            Some(cache) => dml_delete::delete_one_cached(ex, &p.td, &self.policy, input_row, rowid, cache)?,
                            None => dml_delete::delete_one(ex, &p.td, &self.policy, input_row, rowid)?,
                        }
                        .map(|r| (oid, r))
                    } else {
                        crate::dml_inherit::delete_member(ex, &p.td, &self.policy, input_row, member, rowid)?
                    };
                    if let Some((stored_in, deleted)) = deleted {
                        p.count += 1;
                        crate::triggers::record_change(ex.cx, &p.td, TriggerEvent::Delete, Some(&deleted), None);
                        mark_modified(ex, member, rowid)?;
                        if want_returning {
                            let image = if self.returning_versions { deleted.clone() } else { Vec::new() };
                            let mut r = returning_input(deleted, input_row, extra_from);
                            let old = Some((image.as_slice(), stored_in));
                            self.finish_returning(ex, &mut r, stored_in, Version::Old, old, None)?;
                            return Ok(Some(r));
                        }
                    }
                Ok(None)
            }
        }
    }

    /// The end of a RETURNING input row (`ModifyTableNode::returning_versions`): the changed row's relation
    /// and system columns, then the rows before and after the change if they are asked for.
    fn finish_returning(
        &self,
        ex: &Executor,
        r: &mut Row,
        table: pgarbor_common::Oid,
        shown: Version,
        old: Option<(&[Datum], pgarbor_common::Oid)>,
        new: Option<(&[Datum], pgarbor_common::Oid)>,
    ) -> Result<()> {
        let root = self.target.table.oid;
        match old {
            Some((_, source)) if self.op == ModifyOp::Update => {
                check_moved_system(ex, root, source, table, self.returning_routed_system, self.returning_routed_old_system)?;
            }
            _ if self.returning_routed_system => check_routed_system(ex, root, table)?,
            _ => {}
        }
        r.push(Datum::Oid(table));
        ex.push_changed_columns(r, shown, &self.returning_system)?;
        if self.returning_versions {
            let ncols = self.target.table.ncols as usize;
            push_version(r, old, ncols);
            ex.push_changed_columns(r, Version::Old, &self.returning_system)?;
            push_version(r, new, ncols);
            ex.push_changed_columns(r, Version::New, &self.returning_system)?;
        }
        Ok(())
    }

    /// UPDATE or DELETE of one row of a view, which its INSTEAD OF triggers carry out (PG
    /// `ExecIRUpdateTriggers`, `ExecIRDeleteTriggers`). A row the join finds twice fires them twice.
    fn apply_to_view(&self, ex: &mut Executor, p: &mut Progress, input_row: &Row) -> Result<Option<Row>> {
        let (td, view) = (&p.td, self.target.table.oid);
        let old = input_row
            .get(..td.ncols())
            .ok_or_else(|| PgError::internal("view row is narrower than the view"))?
            .to_vec();
        let new = match &self.update {
            Some(spec) => Some(dml_update::build_new_row(ex, td, &self.target, spec, &old, input_row)?),
            None => None,
        };
        let updates = new.is_some();
        let Some(image) = crate::triggers::instead_of_row(ex.cx, td, Some(&old), new)? else { return Ok(None) };
        if updates {
            // The check options of auto-updatable views over this one.
            crate::constraints::check_rls_wco(ex, td, &image, pgarbor_sql::ir::WcoKind::ViewCheck)?;
        }
        p.count += 1;
        ex.cx.stmt.rows_modified += 1;
        if self.returning.is_empty() {
            return Ok(None);
        }
        let mut r = returning_input(image.clone(), input_row, self.returning_extra_from.map(|v| v as usize));
        let new = updates.then_some((image.as_slice(), view));
        self.finish_returning(ex, &mut r, view, Version::New, Some((&old, view)), new)?;
        Ok(Some(r))
    }

    fn finish(&mut self, ex: &mut Executor, p: &Progress) -> Result<()> {
        for (event, updated) in p.events.as_slice().iter().rev() {
            crate::triggers::queue_after_statement(ex.cx, self.target.table.oid, *event, updated)?;
        }
        self.affected = p.count;
        Ok(())
    }

    /// Apply input rows: all of them, or when streaming up to the next RETURNING row.
    pub(super) fn advance(&mut self, ex: &mut Executor) -> Result<()> {
        if !self.started {
            self.started = true;
            self.start(ex)?;
        }
        let Some(mut p) = self.progress.take() else { return Ok(()) };
        while !(self.streaming && !self.queue.is_empty()) {
            let next = match p.pull {
                true => self
                    .input
                    .as_mut()
                    .ok_or_else(|| PgError::internal("ModifyTable missing input operator"))?
                    .next(ex)?,
                false => p.input_rows.next(),
            };
            let Some(input_row) = next else {
                return self.finish(ex, &p);
            };
            ex.tick(&mut p.ticks)?;
            let queued = ex.cx.stmt.after.len();
            if let Some(row) = self.apply(ex, &mut p, &input_row)? {
                let out = eval::eval_exprs(ex, &self.returning, &row)?;
                self.queue.push_back(out);
            }
            if let Some(order) = &mut p.order {
                order.place(&mut ex.cx.stmt.after, queued);
            }
        }
        self.progress = Some(p);
        Ok(())
    }

    /// The target columns the statement names as written (PG `ExecGetInsertedCols` and
    /// `ExecGetUpdatedCols`).
    pub(super) fn written_columns(&self) -> Vec<i16> {
        fn insert(spec: &InsertSpec, out: &mut Vec<i16>) {
            out.extend(&spec.columns);
            if let Some(ConflictPlanAction::DoUpdate { assignments, .. }) = spec.on_conflict.as_ref().map(|c| &c.action) {
                out.extend(assignments.iter().map(|(attnum, _)| *attnum));
            }
        }
        let mut out = Vec::with_capacity(self.insert.as_ref().map_or(0, |s| s.columns.len()));
        let mut updates: Vec<&UpdateSpec> = self.update.iter().collect();
        if let Some(spec) = &self.insert {
            insert(spec, &mut out);
        }
        for action in self.merge.iter().flat_map(|m| &m.actions) {
            match &action.kind {
                MergePlanActionKind::Update(u) => updates.push(u),
                MergePlanActionKind::Insert { spec, .. } => insert(spec, &mut out),
                _ => {}
            }
        }
        out.extend(updates.iter().flat_map(|u| u.assignments.iter().map(|(attnum, _)| *attnum)));
        out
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
