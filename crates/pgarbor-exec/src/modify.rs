//! `ModifyTable` operator: INSERT / UPDATE / DELETE driver (lease EXE-26, sonnet, north-star).
//! PG: `nodeModifyTable.c`. Layout contract: plan.rs `ModifyTableNode` (read its docs first).
//!
//! ## Execution (all work happens inside the FIRST `next` call; later calls only drain RETURNING)
//! 1. `perm::require_relation_privilege` (`INSERT` / `UPDATE` / `DELETE`; columns = supplied / assigned
//!    attnums), `check_writable` with the command name (`INSERT`/`UPDATE`/`DELETE`; 25006 in read-only
//!    transactions) and `lock_relation(table.oid, RowExclusive, Block)`.
//! 2. `td = table_desc(..)`; DRAIN the whole input child into a `Vec<Row>` before writing anything
//!    (Halloween protection: the statement must not see its own writes; also lets row ids of
//!    `INSERT ... SELECT FROM same_table` terminate).
//! 3. Per input row (call `ex.check_interrupts()` every 1024 rows):
//!    * `Insert`: `dml_insert::insert_input_row(.., &mut conflict_state)`; `Some(r)` => count + keep
//!      `r.row` for RETURNING.
//!    * `Update`: `rowid = input[rowid_slot]`; skip duplicates (the same rowid seen before: first match
//!      wins, PG semantics); `dml_update::update_one` (policy from [`epq_policy`]); `Some(new)` => count + keep
//!      `new` (+ the input's extra FROM columns for RETURNING).
//!    * `Delete`: same with `dml_delete::delete_one`; the kept image is the deleted row.
//! 4. After the last row (AFTER events, foreign-key checks among them, fire later: `crate::after`), if
//!    `returning` is non-empty, evaluate the RETURNING expressions for every kept row over the
//!    RETURNING INPUT ROW = `kept image (ncols) ++ input[returning_extra_from..]` (see plan.rs) and
//!    queue the result rows; `rows_affected` = number of rows inserted/updated/deleted (rows skipped by
//!    ON CONFLICT DO NOTHING, concurrently deleted, or `WHERE`-rechecked-away are NOT counted).
//! 5. `next` then yields the queued RETURNING rows (none without RETURNING: the operator returns
//!    `None` right away after the work) and `affected_rows()` returns the count.
//! Errors abort the statement; the transaction layer discards all writes (implicit transaction) or
//! marks the block failed (explicit).
//!
//! ## EvalPlanQual policy ([`epq_policy`])
//! Walk down the UPDATE/DELETE input: a chain of `Filter` nodes ending in `SeqScan` / `IndexScan` on the
//! target table (`with_rowid`) with nothing else (no joins, no `ProjectSet`, no sub-queries as the
//! scan source) is "simple": the quals to re-check are the scan `filter`, the `index_cond`s (when the scan
//! is an `IndexScan`) and every `Filter::predicate`, all expressed over the target table row. Anything
//! else yields `EpqPolicy { quals: None }`.
//! `InputRef` slots in those quals index the scan's output = the table row, so they can be evaluated
//! directly over a `latest` image.
use std::collections::{HashSet, VecDeque};
use std::rc::Rc;

use pgarbor_catalog::model::{acl_mode, TriggerEvent};
use pgarbor_common::{PgError, Result};
use pgarbor_core::locks::LockMode;
use pgarbor_core::WaitPolicy;
use pgarbor_plan::plan::{
    ConflictPlanAction, InsertSpec, MergePlanActionKind, MergeSpec, ModifyOp, ModifyTableNode, ModifyTarget, NodeKind,
    PlanNode, UpdateSpec,
};
use pgarbor_sql::ir::MergeMatchKind;
use pgarbor_sql::ir::BoundExpr;
use pgarbor_types::Datum;

use crate::build::BuildCtx;
use crate::dml_conflict::ConflictState;
use crate::dml_delete;
use crate::dml_insert;
use crate::dml_update::{self, EpqPolicy};
use crate::error;
use crate::eval;
use crate::perm;
use crate::runtime::{Executor, Row, RowSource};
use crate::tabledesc::{table_desc, TableDesc};

/// Runtime state of one `ModifyTable` operator (module docs). Owns copies of everything it needs.
struct ModifyTableOp {
    op: ModifyOp,
    target: ModifyTarget,
    input: Box<dyn RowSource>,
    rowid_slot: Option<u32>,
    insert: Option<InsertSpec>,
    update: Option<UpdateSpec>,
    returning: Vec<BoundExpr>,
    returning_extra_from: Option<u32>,
    returning_versions: bool,
    merge: Option<MergeSpec>,
    policy: EpqPolicy,
    /// The first `next` call has started the statement.
    started: bool,
    /// Change one row per `next` call (a data-modifying CTE), not all of them in the first.
    streaming: bool,
    /// Input rows still to be applied; `None` before the start and once the statement is finished.
    progress: Option<Progress>,
    /// Rows inserted / updated / deleted.
    affected: u64,
    /// RETURNING rows not yet handed out.
    queue: VecDeque<Row>,
}

/// A statement between its first and its last input row.
struct Progress {
    td: Rc<TableDesc>,
    events: Vec<(TriggerEvent, Vec<i16>)>,
    input_rows: std::vec::IntoIter<Row>,
    count: u64,
    seen: HashSet<(pgarbor_common::Oid, u64)>,
    conflict: ConflictState,
    ticks: u32,
}

/// Build the ModifyTable operator (module docs). Privilege, read-only and ON CONFLICT UPDATE privilege
/// checks happen here; the table lock and all writes happen in the first `next`.
pub fn build_modify_table(node: &PlanNode, n: &ModifyTableNode, b: &mut BuildCtx) -> Result<Box<dyn RowSource>> {
    let _ = node;
    let oid = n.target.table.oid;
    let as_user = n.target.table.check_as;
    let (command, mode, columns): (&str, u32, Vec<i16>) = match n.op {
        ModifyOp::Insert => {
            let spec = n
                .insert
                .as_ref()
                .ok_or_else(|| PgError::internal("INSERT ModifyTable without an insert spec"))?;
            ("INSERT", acl_mode::INSERT, spec.columns.clone())
        }
        ModifyOp::Update => {
            let spec = n
                .update
                .as_ref()
                .ok_or_else(|| PgError::internal("UPDATE ModifyTable without an update spec"))?;
            ("UPDATE", acl_mode::UPDATE, spec.assignments.iter().map(|(attnum, _)| *attnum).collect())
        }
        ModifyOp::Delete => ("DELETE", acl_mode::DELETE, Vec::new()),
        ModifyOp::Merge => {
            let spec = n.merge.as_ref().ok_or_else(|| PgError::internal("MERGE ModifyTable without a merge spec"))?;
            for a in &spec.actions {
                match &a.kind {
                    MergePlanActionKind::Update(u) => {
                        let cols: Vec<i16> = u.assignments.iter().map(|(attnum, _)| *attnum).collect();
                        perm::require_relation_privilege_as(&b.cx.se, oid, acl_mode::UPDATE, &cols, as_user)?;
                    }
                    MergePlanActionKind::Insert { spec, .. } => {
                        perm::require_relation_privilege_as(&b.cx.se, oid, acl_mode::INSERT, &spec.columns, as_user)?;
                    }
                    MergePlanActionKind::Delete => {
                        perm::require_relation_privilege_as(&b.cx.se, oid, acl_mode::DELETE, &[], as_user)?;
                    }
                    MergePlanActionKind::DoNothing => {}
                }
            }
            ("MERGE", 0, Vec::new())
        }
    };
    if n.op != ModifyOp::Insert && n.rowid_slot.is_none() {
        return Err(PgError::internal("UPDATE/DELETE ModifyTable without a rowid slot"));
    }
    if mode != 0 {
        perm::require_relation_privilege_as(&b.cx.se, oid, mode, &columns, as_user)?;
    }
    let read = &n.target.table.select_cols;
    if !read.is_empty() {
        let whole = read.iter().any(|a| *a <= 0);
        perm::require_relation_privilege_as(&b.cx.se, oid, acl_mode::SELECT, if whole { &[] } else { read }, as_user)?;
    }
    if let Some(spec) = &n.insert {
        if let Some(conflict) = &spec.on_conflict {
            if let ConflictPlanAction::DoUpdate { assignments, .. } = &conflict.action {
                let assigned: Vec<i16> = assignments.iter().map(|(attnum, _)| *attnum).collect();
                perm::require_relation_privilege_as(&b.cx.se, oid, acl_mode::UPDATE, &assigned, as_user)?;
            }
        }
    }
    b.cx.txn.check_writable(command)?;
    let input = b.child(&n.input)?;
    let policy = match n.op {
        ModifyOp::Insert => EpqPolicy::default(),
        ModifyOp::Update | ModifyOp::Delete => epq_policy(&n.input)?,
        // The MERGE input is a join: a concurrently changed target row is a serialization failure.
        ModifyOp::Merge => EpqPolicy { quals: None, merge: true },
    };
    Ok(Box::new(ModifyTableOp {
        op: n.op,
        target: n.target.clone(),
        input,
        rowid_slot: n.rowid_slot,
        insert: n.insert.clone(),
        update: n.update.clone(),
        returning: n.returning.clone(),
        returning_extra_from: n.returning_extra_from,
        returning_versions: n.returning_versions,
        merge: n.merge.clone(),
        policy,
        started: false,
        streaming: false,
        progress: None,
        affected: 0,
        queue: VecDeque::new(),
    }))
}

impl ModifyTableOp {
    /// The events whose statement triggers this command fires, in BEFORE order (AFTER is reversed),
    /// with the columns each UPDATE assigns.
    fn statement_events(&self, ex: &Executor, oid: pgarbor_common::Oid) -> Result<Vec<(TriggerEvent, Vec<i16>)>> {
        Ok(match self.op {
            ModifyOp::Insert => {
                let mut events = vec![(TriggerEvent::Insert, Vec::new())];
                let conflict = self.insert.as_ref().and_then(|s| s.on_conflict.as_ref());
                if let Some(ConflictPlanAction::DoUpdate { assignments, .. }) = conflict.map(|c| &c.action) {
                    events.push((TriggerEvent::Update, assignments.iter().map(|(a, _)| *a).collect()));
                }
                events
            }
            ModifyOp::Update => {
                let updated = self.update.as_ref().map(dml_update::trigger_columns).transpose()?.unwrap_or_default();
                vec![(TriggerEvent::Update, updated)]
            }
            ModifyOp::Delete => vec![(TriggerEvent::Delete, Vec::new())],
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
                            for attnum in dml_update::trigger_columns(u)? {
                                if !updated.contains(&attnum) {
                                    updated.push(attnum);
                                }
                            }
                        }
                        MergePlanActionKind::DoNothing => {}
                    }
                }
                let mut events = Vec::new();
                if has_insert {
                    events.push((TriggerEvent::Insert, Vec::new()));
                }
                if has_update {
                    events.push((TriggerEvent::Update, updated));
                }
                if has_delete {
                    events.push((TriggerEvent::Delete, Vec::new()));
                }
                events
            }
        })
    }

    /// Lock the target, drain the input, apply every row and evaluate RETURNING into `queue` (module docs, steps 1-4).
    /// Lock, fire the BEFORE STATEMENT triggers and read the input. MERGE also runs here.
    fn start(&mut self, ex: &mut Executor) -> Result<()> {
        let oid = self.target.table.oid;
        let locked = ex.txn().lock_relation(oid, LockMode::RowExclusive, WaitPolicy::Block)?;
        if !locked {
            return Err(error::relation_lock_not_available(&self.target.table.name));
        }
        let td = table_desc(&*ex.cx, oid)?;

        let events = self.statement_events(ex, oid)?;
        for (event, updated) in &events {
            crate::triggers::before_statement_once(ex.cx, oid, *event, updated)?;
        }

        // Halloween protection: nothing is written before the whole input has been read.
        let mut input_rows: Vec<Row> = Vec::new();
        let mut ticks: u32 = 0;
        while let Some(row) = self.input.next(ex)? {
            ex.tick(&mut ticks)?;
            input_rows.push(row);
        }

        let mut p = Progress {
            td,
            events,
            input_rows: Vec::new().into_iter(),
            count: 0,
            seen: HashSet::new(),
            conflict: ConflictState::default(),
            ticks,
        };
        if self.op == ModifyOp::Merge {
            let spec = self.merge.as_ref().ok_or_else(|| PgError::internal("MERGE ModifyTable without a merge spec"))?;
            let want_returning = !self.returning.is_empty();
            let mut kept: Vec<Row> = Vec::new();
            p.count = run_merge(ex, &p.td, &self.target, spec, &self.policy, self.rowid_slot, &input_rows, want_returning, &mut kept, &mut p.ticks)?;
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
                    if let Some(inserted) =
                        dml_insert::insert_input_row(ex, &p.td, spec, input_row, &mut p.conflict)?
                    {
                        p.count += 1;
                        let event = if inserted.old.is_some() { TriggerEvent::Update } else { TriggerEvent::Insert };
                        crate::triggers::record_change(ex.cx, &p.td, event, inserted.old.as_deref(), Some(&inserted.row));
                        if inserted.old.is_some() {
                            // Another part of the statement must not write the updated row again.
                            ex.rt.modified_rows.insert((inserted.table, inserted.rowid));
                        }
                        if want_returning {
                            let image = if self.returning_versions { inserted.row.clone() } else { Vec::new() };
                            let mut r = returning_input(inserted.row, input_row, extra_from);
                            r.push(Datum::Oid(inserted.table));
                            if self.returning_versions {
                                let old = inserted.old.as_deref().map(|row| (row, inserted.table));
                                push_version(&mut r, old, p.td.ncols());
                                push_version(&mut r, Some((&image, inserted.table)), p.td.ncols());
                            }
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
                    if !p.seen.insert((member, rowid)) || ex.rt.modified_rows.contains(&(member, rowid)) {
                        return Ok(None);
                    }
                    let updated = if member == oid {
                        dml_update::update_one(ex, &p.td, &self.target, spec, &self.policy, input_row, rowid)?
                            .map(|(old, new)| (oid, old, oid, new))
                    } else {
                        crate::dml_inherit::update_member(ex, &p.td, &self.target, spec, input_row, member, rowid)?
                    };
                    if let Some((was_in, old_row, stored_in, new_row)) = updated
                    {
                        p.count += 1;
                        crate::triggers::record_change(ex.cx, &p.td, TriggerEvent::Update, Some(&old_row), Some(&new_row));
                        ex.rt.modified_rows.insert((member, rowid));
                        if want_returning {
                            let image = if self.returning_versions { new_row.clone() } else { Vec::new() };
                            let mut r = returning_input(new_row, input_row, extra_from);
                            r.push(Datum::Oid(stored_in));
                            if self.returning_versions {
                                push_version(&mut r, Some((&old_row, was_in)), p.td.ncols());
                                push_version(&mut r, Some((&image, stored_in)), p.td.ncols());
                            }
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
                    if !p.seen.insert((member, rowid)) || ex.rt.modified_rows.contains(&(member, rowid)) {
                        return Ok(None);
                    }
                    let deleted = if member == oid {
                        dml_delete::delete_one(ex, &p.td, &self.policy, input_row, rowid)?.map(|r| (oid, r))
                    } else {
                        crate::dml_inherit::delete_member(ex, &p.td, member, rowid)?
                    };
                    if let Some((stored_in, deleted)) = deleted {
                        p.count += 1;
                        crate::triggers::record_change(ex.cx, &p.td, TriggerEvent::Delete, Some(&deleted), None);
                        ex.rt.modified_rows.insert((member, rowid));
                        if want_returning {
                            let image = if self.returning_versions { deleted.clone() } else { Vec::new() };
                            let mut r = returning_input(deleted, input_row, extra_from);
                            r.push(Datum::Oid(stored_in));
                            if self.returning_versions {
                                push_version(&mut r, Some((&image, stored_in)), p.td.ncols());
                                push_version(&mut r, None, p.td.ncols());
                            }
                            return Ok(Some(r));
                        }
                    }
                Ok(None)
            }
        }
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
        r.push(Datum::Oid(view));
        if self.returning_versions {
            push_version(&mut r, Some((&old, view)), td.ncols());
            push_version(&mut r, updates.then_some((image.as_slice(), view)), td.ncols());
        }
        Ok(Some(r))
    }

    fn finish(&mut self, ex: &mut Executor, p: &Progress) -> Result<()> {
        for (event, updated) in p.events.iter().rev() {
            crate::triggers::queue_after_statement(ex.cx, self.target.table.oid, *event, updated)?;
        }
        self.affected = p.count;
        Ok(())
    }

    /// Apply input rows: all of them, or when streaming up to the next RETURNING row.
    fn advance(&mut self, ex: &mut Executor) -> Result<()> {
        if !self.started {
            self.started = true;
            self.start(ex)?;
        }
        let Some(mut p) = self.progress.take() else { return Ok(()) };
        while !(self.streaming && !self.queue.is_empty()) {
            let Some(input_row) = p.input_rows.next() else {
                return self.finish(ex, &p);
            };
            ex.tick(&mut p.ticks)?;
            if let Some(row) = self.apply(ex, &mut p, &input_row)? {
                let out = eval::eval_exprs(ex, &self.returning, &row)?;
                self.queue.push_back(out);
            }
        }
        self.progress = Some(p);
        Ok(())
    }
}

impl RowSource for ModifyTableOp {
    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        if !self.started || (self.queue.is_empty() && self.progress.is_some()) {
            let pushed = !self.target.wco.is_empty();
            if pushed {
                ex.cx.stmt.wco.push((self.target.table.oid, self.target.wco.clone()));
            }
            let result = self.advance(ex);
            if pushed {
                ex.cx.stmt.wco.pop();
            }
            result?;
        }
        Ok(self.queue.pop_front())
    }

    fn stream_rows(&mut self) {
        self.streaming = true;
    }

    fn rescan(&mut self, _ex: &mut Executor, _params: &[Datum]) -> Result<()> {
        if self.started {
            return Err(PgError::internal("ModifyTable cannot be rescanned after it has run"));
        }
        Ok(())
    }

    fn affected_rows(&self) -> Option<u64> {
        Some(self.affected)
    }
}

/// 21000 for a MERGE that updates or deletes the same target row twice (PG `ExecMergeMatched`).
fn merge_twice() -> PgError {
    PgError::new(pgarbor_common::SqlState::CARDINALITY_VIOLATION, "MERGE command cannot affect row a second time")
        .with_hint("Ensure that not more than one source row matches any one target row.")
}

/// MERGE: classify each joined input row, run the first applicable WHEN action (plan.rs `MergeSpec`).
/// Returns the number of rows inserted/updated/deleted; RETURNING input rows go to `kept`.
#[allow(clippy::too_many_arguments)]
fn run_merge(
    ex: &mut Executor,
    td: &crate::tabledesc::TableDesc,
    target: &ModifyTarget,
    spec: &MergeSpec,
    policy: &EpqPolicy,
    rowid_slot: Option<u32>,
    input_rows: &[Row],
    want_returning: bool,
    kept: &mut Vec<Row>,
    ticks: &mut u32,
) -> Result<u64> {
    let ncols = td.ncols();
    let marker = spec.source_marker_slot as usize;
    let mut touched: HashSet<u64> = HashSet::new();
    let mut conflict = ConflictState::default();
    let mut count: u64 = 0;
    let nulls = vec![Datum::Null; ncols];
    let ret_row = |image: &[Datum], old: &[Datum], new: &[Datum], input: &[Datum], action: &str| -> Row {
        let mut r: Row = Vec::with_capacity(3 * ncols + input.len() + 3);
        r.extend_from_slice(image);
        r.extend_from_slice(old);
        r.extend_from_slice(new);
        r.extend_from_slice(input);
        r.push(Datum::Text(action.to_string()));
        for absent in [action == "INSERT", action == "DELETE"] {
            r.push(if absent { Datum::Null } else { Datum::Oid(td.oid) });
        }
        r
    };
    for input_row in input_rows {
        ex.tick(ticks)?;
        let rowid = rowid_of(input_row, rowid_slot)?;
        let has_source = input_row.get(marker).is_some_and(|d| !d.is_null());
        let kind = match (rowid.is_some(), has_source) {
            (true, true) => MergeMatchKind::Matched,
            (true, false) => MergeMatchKind::NotMatchedBySource,
            (false, true) => MergeMatchKind::NotMatchedByTarget,
            (false, false) => continue,
        };
        for a in spec.actions.iter().filter(|a| a.match_kind == kind) {
            if let Some(c) = &a.condition {
                if !eval::eval_qual(ex, c, input_row)? {
                    continue;
                }
            }
            match &a.kind {
                MergePlanActionKind::DoNothing => {}
                MergePlanActionKind::Update(u) => {
                    let rowid = rowid.ok_or_else(|| PgError::internal("MERGE UPDATE without a target row"))?;
                    // As in PostgreSQL, a row this statement already wrote (a CTE) is an error too.
                    if !touched.insert(rowid) || ex.rt.modified_rows.contains(&(target.table.oid, rowid)) {
                        return Err(merge_twice());
                    }
                    let old: Vec<Datum> = spec
                        .target_slots
                        .iter()
                        .map(|s| s.and_then(|s| input_row.get(s as usize).cloned()).unwrap_or(Datum::Null))
                        .collect();
                    crate::constraints::check_rls_wco(ex, td, &old, pgarbor_sql::ir::WcoKind::RlsMergeUpdate)?;
                    if let Some((stored, new_row)) = dml_update::update_one(ex, td, target, u, policy, input_row, rowid)? {
                        count += 1;
                        crate::triggers::record_change(ex.cx, td, TriggerEvent::Update, Some(&stored), Some(&new_row));
                        ex.rt.modified_rows.insert((target.table.oid, rowid));
                        if want_returning {
                            kept.push(ret_row(&new_row, &old, &new_row, input_row, "UPDATE"));
                        }
                    }
                }
                MergePlanActionKind::Delete => {
                    let rowid = rowid.ok_or_else(|| PgError::internal("MERGE DELETE without a target row"))?;
                    // As in PostgreSQL, a row this statement already wrote (a CTE) is an error too.
                    if !touched.insert(rowid) || ex.rt.modified_rows.contains(&(target.table.oid, rowid)) {
                        return Err(merge_twice());
                    }
                    let existing: Vec<Datum> = spec
                        .target_slots
                        .iter()
                        .map(|s| s.and_then(|s| input_row.get(s as usize).cloned()).unwrap_or(Datum::Null))
                        .collect();
                    crate::constraints::check_rls_wco(ex, td, &existing, pgarbor_sql::ir::WcoKind::RlsMergeDelete)?;
                    if let Some(old) = dml_delete::delete_one(ex, td, policy, input_row, rowid)? {
                        count += 1;
                        crate::triggers::record_change(ex.cx, td, TriggerEvent::Delete, Some(&old), None);
                        ex.rt.modified_rows.insert((target.table.oid, rowid));
                        if want_returning {
                            kept.push(ret_row(&old, &old, &nulls, input_row, "DELETE"));
                        }
                    }
                }
                MergePlanActionKind::Insert { values, spec: ins } => {
                    let vals = eval::eval_exprs(ex, values, input_row)?;
                    if let Some(inserted) = dml_insert::insert_input_row(ex, td, ins, &vals, &mut conflict)? {
                        count += 1;
                        crate::triggers::record_change(ex.cx, td, TriggerEvent::Insert, None, Some(&inserted.row));
                        if want_returning {
                            kept.push(ret_row(&inserted.row, &nulls, &inserted.row, input_row, "INSERT"));
                        }
                    }
                }
            }
            break;
        }
    }
    Ok(count)
}

/// Target rowid of an input row: `Ok(None)` for a NULL rowid slot (no target row).
fn rowid_of(input: &[Datum], slot: Option<u32>) -> Result<Option<u64>> {
    let slot = match slot {
        Some(s) => s as usize,
        None => return Err(PgError::internal("ModifyTable: missing rowid slot")),
    };
    match input.get(slot) {
        Some(Datum::Int8(v)) => Ok(Some(*v as u64)),
        Some(Datum::Null) => Ok(None),
        Some(_) => Err(PgError::internal("ModifyTable: rowid slot is not int8")),
        None => Err(PgError::internal("ModifyTable: rowid slot out of range")),
    }
}

/// Append one row version and its relation OID to the RETURNING input row, or NULLs when there is none.
fn push_version(out: &mut Row, version: Option<(&[Datum], pgarbor_common::Oid)>, ncols: usize) {
    match version {
        Some((row, table)) => {
            out.extend_from_slice(row);
            out.push(Datum::Oid(table));
        }
        None => out.resize(out.len() + ncols + 1, Datum::Null),
    }
}

/// RETURNING input row: the stored image followed by the input's extra FROM/USING columns.
fn returning_input(mut image: Row, input: &[Datum], extra_from: Option<usize>) -> Row {
    if let Some(from) = extra_from {
        if let Some(extra) = input.get(from..) {
            image.extend_from_slice(extra);
        }
    }
    image
}

/// Derive the EvalPlanQual policy from the ModifyTable input subtree (module docs).
pub fn epq_policy(input: &PlanNode) -> Result<EpqPolicy> {
    // Filters encountered walking down from the top; applied bottom-up below.
    let mut filters: Vec<&BoundExpr> = Vec::new();
    let mut cur = input;
    loop {
        match &cur.kind {
            NodeKind::Filter(f) => {
                filters.push(&f.predicate);
                cur = &f.input;
            }
            NodeKind::SeqScan(s) => {
                if !s.with_rowid {
                    return Ok(EpqPolicy { quals: None, merge: false });
                }
                let mut quals: Vec<BoundExpr> = Vec::new();
                if let Some(q) = &s.filter {
                    quals.push(q.clone());
                }
                return Ok(EpqPolicy { quals: Some(finish_quals(quals, &filters)), merge: false });
            }
            NodeKind::BitmapHeapScan(s) => {
                if !s.with_rowid {
                    return Ok(EpqPolicy { quals: None, merge: false });
                }
                let mut quals: Vec<BoundExpr> = s.recheck.clone();
                if let Some(q) = &s.filter {
                    quals.push(q.clone());
                }
                return Ok(EpqPolicy { quals: Some(finish_quals(quals, &filters)), merge: false });
            }
            NodeKind::IndexScan(s) => {
                if !s.with_rowid {
                    return Ok(EpqPolicy { quals: None, merge: false });
                }
                let mut quals: Vec<BoundExpr> = s.index_cond.clone();
                if let Some(q) = &s.filter {
                    quals.push(q.clone());
                }
                return Ok(EpqPolicy { quals: Some(finish_quals(quals, &filters)), merge: false });
            }
            _ => return Ok(EpqPolicy { quals: None, merge: false }),
        }
    }
}

/// Append the filter predicates (collected top-down) to the scan quals, innermost first.
fn finish_quals(mut quals: Vec<BoundExpr>, filters_top_down: &[&BoundExpr]) -> Vec<BoundExpr> {
    for pred in filters_top_down.iter().rev() {
        quals.push((*pred).clone());
    }
    quals
}

#[cfg(test)]
mod tests {
    use super::*;
    use pgarbor_plan::plan::{FilterNode, OutCol, ResultNode, SeqScan, TableRef};
    use pgarbor_sql::ir::ExprKind;
    use pgarbor_types::TypeId;

    fn bool_expr(v: bool) -> BoundExpr {
        BoundExpr { kind: ExprKind::Const(Datum::Bool(v)), ty: TypeId::of(16) }
    }

    fn seq_scan(filter: Option<BoundExpr>, with_rowid: bool) -> PlanNode {
        let table = TableRef {
            check_as: None,
            select_cols: Vec::new(),
            oid: 16400,
            schema: "public".to_string(),
            name: "t".to_string(),
            alias: "t".to_string(),
            ncols: 1,
            col_types: vec![TypeId::of(23)],
        };
        let out = vec![OutCol { name: "a".to_string(), ty: TypeId::of(23) }];
        PlanNode::new(NodeKind::SeqScan(SeqScan { table, filter, with_rowid, needed: vec![true], sample: None }), out)
    }

    fn filter_over(input: PlanNode, pred: BoundExpr) -> PlanNode {
        let out = input.out.clone();
        PlanNode::new(NodeKind::Filter(Box::new(FilterNode { input, predicate: pred })), out)
    }

    #[test]
    fn epq_plain_seq_scan_has_no_quals() {
        let p = epq_policy(&seq_scan(None, true)).unwrap();
        assert_eq!(p.quals.as_ref().map(|q| q.len()), Some(0));
    }

    #[test]
    fn epq_filter_over_seq_scan_collects_scan_then_filter_quals() {
        let plan = filter_over(seq_scan(Some(bool_expr(true)), true), bool_expr(false));
        let p = epq_policy(&plan).unwrap();
        let quals = p.quals.expect("simple shape must yield quals");
        assert_eq!(quals.len(), 2);
        assert!(matches!(quals[0].kind, ExprKind::Const(Datum::Bool(true))));
        assert!(matches!(quals[1].kind, ExprKind::Const(Datum::Bool(false))));
    }

    #[test]
    fn epq_join_like_input_has_no_quals() {
        let res = PlanNode::new(NodeKind::Result(ResultNode { exprs: vec![], one_time_filter: None }), vec![]);
        assert!(epq_policy(&res).unwrap().quals.is_none());
    }

    #[test]
    fn epq_scan_without_rowid_has_no_quals() {
        assert!(epq_policy(&seq_scan(None, false)).unwrap().quals.is_none());
    }

    #[test]
    fn rowid_of_reads_int8_and_null() {
        let row = vec![Datum::Int4(1), Datum::Int8(-1), Datum::Null];
        assert_eq!(rowid_of(&row, Some(1)).unwrap(), Some(u64::MAX));
        assert_eq!(rowid_of(&row, Some(2)).unwrap(), None);
        assert!(rowid_of(&row, Some(0)).is_err());
        assert!(rowid_of(&row, Some(9)).is_err());
        assert!(rowid_of(&row, None).is_err());
    }

    #[test]
    fn returning_input_appends_extra_columns() {
        let input = vec![Datum::Int4(1), Datum::Int4(2), Datum::Int4(3)];
        let image = vec![Datum::Int4(9)];
        let out = returning_input(image.clone(), &input, Some(1));
        assert_eq!(out, vec![Datum::Int4(9), Datum::Int4(2), Datum::Int4(3)]);
        assert_eq!(returning_input(image.clone(), &input, None), image);
        assert_eq!(returning_input(image.clone(), &input, Some(7)), image);
    }
}
