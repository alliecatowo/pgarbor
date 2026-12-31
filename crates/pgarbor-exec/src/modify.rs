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
//!    Errors abort the statement; the transaction layer discards all writes (implicit transaction) or
//!    marks the block failed (explicit).
//!
//! ## EvalPlanQual policy ([`epq_policy`])
//! Walk down the UPDATE/DELETE input: a chain of `Filter` nodes ending in `SeqScan` / `IndexScan` on the
//! target table (`with_rowid`) with nothing else (no joins, no `ProjectSet`, no sub-queries as the
//! scan source) is "simple": the quals to re-check are the scan `filter`, the `index_cond`s (when the scan
//! is an `IndexScan`) and every `Filter::predicate`, all expressed over the target table row. Anything
//! else yields `EpqPolicy { quals: None }`, with the whole plan to run again ([`Recheck`]) when it reaches the target.
//! `InputRef` slots in those quals index the scan's output = the table row, so they can be evaluated
//! directly over a `latest` image.
//! A target with inheritance members reads an `Append` of such scans, each under a projection to the target's
//! layout, or the only one that pruning left: `EpqPolicy::members` has the quals of each member.
//! MERGE tests a changed row, of the target or a member, with its own join condition (`lock_merge_target`).
use std::borrow::Cow;
use std::collections::{HashSet, VecDeque};
use std::rc::Rc;

use pgarbor_catalog::model::{acl_mode, Persistence, RelKind, TriggerEvent};
use pgarbor_common::{PgError, Result};
use pgarbor_plan::explain_fmt::{MergeTuples, ScanCounters};
use pgarbor_plan::plan::{
    ConflictPlanAction, InsertSpec, MergePlanActionKind, MergeSpec, ModifyOp, ModifyTableNode, ModifyTarget, NodeKind,
    PlanKind, PlanNode, UpdateSpec,
};
use pgarbor_sql::ir::BoundExpr;
use pgarbor_types::Datum;

use crate::build::BuildCtx;
use crate::dml_conflict::ConflictState;
use crate::dml_delete;
use crate::dml_update::EpqPolicy;
use crate::perm;
use crate::runtime::{Executor, Row, RowSource};
use crate::tabledesc::TableDesc;

#[path = "modify_epq.rs"]
mod epq;
#[path = "modify_exec.rs"]
mod exec;
#[path = "modify_helpers.rs"]
mod helpers;
#[path = "modify_merge.rs"]
mod merge;

pub use epq::epq_policy;
pub(crate) use helpers::{check_routed_system, push_version, returning_input, written_by_statement};
pub(crate) use merge::merge_twice;

/// Runtime state of one `ModifyTable` operator (module docs). Owns copies of everything it needs.
struct ModifyTableOp {
    /// Its number among the parts of the statement that change a table, as `TriggerStats` counts them.
    part: usize,
    /// The target is a temporary relation, writable in a read-only transaction.
    temp_target: bool,
    /// Input is a bare unfiltered `SeqScan` on the target table (eligible for bulk `RangeDelete`).
    is_full_table_seq_scan: bool,
    op: ModifyOp,
    target: ModifyTarget,
    input: Option<Box<dyn RowSource>>,
    /// Pre-extracted constant `VALUES` rows for single-pass `INSERT` (avoids cloning through `ValuesScan`).
    const_values: Option<Vec<Row>>,
    rowid_slot: Option<u32>,
    insert: Option<InsertSpec>,
    /// `(input slot, target attnum)` of the input columns that tell a compression method.
    carried: Vec<(usize, i16)>,
    update: Option<UpdateSpec>,
    returning: Vec<BoundExpr>,
    returning_extra_from: Option<u32>,
    returning_versions: bool,
    returning_routed_system: bool,
    returning_routed_old_system: bool,
    /// System columns after each `tableoid` of the RETURNING input.
    returning_system: Vec<i16>,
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
    /// What a MERGE that has run did with its input rows (`EXPLAIN ANALYZE`).
    merge_tuples: Option<MergeTuples>,
    /// RETURNING rows not yet handed out.
    queue: VecDeque<Row>,
}

/// Whether `ModifyTable` should pull rows one at a time instead of draining its whole input first.
/// Data-modifying CTE `INSERT`s also stream when a read view protects them from seeing their own writes
/// (PG `with.sql`: interleaved `INSERT`/`UPDATE` heap ordering).
fn should_pull_input(op: ModifyOp, streaming: bool, has_view: bool, kind: RelKind) -> bool {
    has_view
        && matches!(kind, RelKind::Table | RelKind::PartitionedTable)
        && (matches!(op, ModifyOp::Update | ModifyOp::Delete | ModifyOp::Merge)
            || (op == ModifyOp::Insert && streaming))
}

/// What the statement needs besides writing its target table: reading it, and the views it came through.
pub(crate) fn require_target(se: &crate::context::SessionEnv, n: &ModifyTableNode) -> Result<()> {
    n.target.meta.requires.iter().try_for_each(|need| perm::require(se, need))
}

/// Inline dedup set for `(table, rowid)` to avoid allocating a `HashSet` on single-row PK DML.
enum SmallSeen {
    Inline { buf: [(pgarbor_common::Oid, u64); 4], len: usize },
    Heap(HashSet<(pgarbor_common::Oid, u64)>),
}

impl Default for SmallSeen {
    fn default() -> Self {
        SmallSeen::Inline { buf: [(0, 0); 4], len: 0 }
    }
}

impl SmallSeen {
    fn insert(&mut self, key: (pgarbor_common::Oid, u64)) -> bool {
        match self {
            SmallSeen::Inline { buf, len } => {
                if buf[..*len].contains(&key) {
                    return false;
                }
                if *len < buf.len() {
                    buf[*len] = key;
                    *len += 1;
                    return true;
                }
                let mut set = HashSet::with_capacity(8);
                for &k in &buf[..*len] {
                    set.insert(k);
                }
                set.insert(key);
                *self = SmallSeen::Heap(set);
                true
            }
            SmallSeen::Heap(set) => set.insert(key),
        }
    }
}

/// Inline list of statement trigger events (at most 3: INSERT, UPDATE, DELETE).
struct StatementEvents {
    items: [(TriggerEvent, Vec<i16>); 3],
    len: usize,
}

impl Default for StatementEvents {
    fn default() -> Self {
        Self {
            items: [
                (TriggerEvent::Insert, Vec::new()),
                (TriggerEvent::Update, Vec::new()),
                (TriggerEvent::Delete, Vec::new()),
            ],
            len: 0,
        }
    }
}

impl StatementEvents {
    fn push(&mut self, event: TriggerEvent, updated: Vec<i16>) {
        if self.len < self.items.len() {
            self.items[self.len] = (event, updated);
            self.len += 1;
        }
    }
    fn as_slice(&self) -> &[(TriggerEvent, Vec<i16>)] {
        &self.items[..self.len]
    }
}

/// A statement between its first and its last input row.
struct Progress {
    td: Rc<TableDesc>,
    events: StatementEvents,
    input_rows: std::vec::IntoIter<Row>,
    count: u64,
    seen: SmallSeen,
    conflict: ConflictState,
    delete_cache: Option<dml_delete::DeleteCache>,
    ticks: u32,
    /// Set when a data-modifying CTE queued AFTER events while the input was read.
    order: Option<EventOrder>,
    /// Each input row is read when its turn comes.
    pull: bool,
}

/// PG writes each row as the plan below produces it, so a row's AFTER events precede whatever the
/// plan queues afterwards (the rest of a CTE's rows and its AFTER STATEMENT triggers). The input is
/// read whole here, so each row remembers where its events belong.
struct EventOrder {
    /// Length of the AFTER queue when each remaining input row arrived.
    marks: std::vec::IntoIter<usize>,
    /// Events moved forward so far.
    moved: usize,
}

impl EventOrder {
    /// Move the events queued since the queue was `queued` long to where the current row arrived.
    fn place<T>(&mut self, after: &mut [T], queued: usize) {
        let Some(mark) = self.marks.next() else { return };
        let at = mark + self.moved;
        if at < queued && queued <= after.len() {
            let added = after.len() - queued;
            if let Some(tail) = after.get_mut(at..) {
                tail.rotate_right(added);
                self.moved += added;
            }
        }
    }
}

/// Build the ModifyTable operator (module docs). Privilege, read-only and ON CONFLICT UPDATE privilege
/// checks happen here; the table lock and all writes happen in the first `next`.
pub fn build_modify_table(node: &PlanNode, n: &ModifyTableNode, b: &mut BuildCtx) -> Result<Box<dyn RowSource>> {
    let _ = node;
    let part = b.changes;
    b.changes += 1;
    let oid = n.target.table.oid;
    let as_user = n.target.table.check_as;
    require_target(&b.cx.se, n)?;
    if b.cx.se.env.snapshot().relation(oid).is_some_and(|r| r.is_virtual() || r.kind == RelKind::Toast) {
        return crate::catalog_update::build(n, b);
    }
    let (command, mode, columns): (&str, u32, Cow<'_, [i16]>) = match n.op {
        ModifyOp::Insert => {
            let spec = n
                .insert
                .as_ref()
                .ok_or_else(|| PgError::internal("INSERT ModifyTable without an insert spec"))?;
            ("INSERT", acl_mode::INSERT, Cow::Borrowed(&spec.columns))
        }
        ModifyOp::Update => {
            let spec = n
                .update
                .as_ref()
                .ok_or_else(|| PgError::internal("UPDATE ModifyTable without an update spec"))?;
            ("UPDATE", acl_mode::UPDATE, Cow::Owned(spec.assignments.iter().map(|(attnum, _)| *attnum).collect()))
        }
        ModifyOp::Delete => ("DELETE", acl_mode::DELETE, Cow::Borrowed(&[])),
        ModifyOp::Merge => {
            let spec = n.merge.as_ref().ok_or_else(|| PgError::internal("MERGE ModifyTable without a merge spec"))?;
            for a in &spec.actions {
                match &a.kind {
                    MergePlanActionKind::Update(u) => {
                        let cols: Vec<i16> = u.assignments.iter().map(|(attnum, _)| *attnum).collect();
                        perm::require_relation_privilege_as(&b.cx.se, oid, acl_mode::UPDATE, &cols, as_user)?;
                    }
                    MergePlanActionKind::Insert { spec, .. } => {
                        perm::require_columns(&b.cx.se, oid, acl_mode::INSERT, &spec.columns, as_user)?;
                    }
                    MergePlanActionKind::Delete => {
                        perm::require_relation_privilege_as(&b.cx.se, oid, acl_mode::DELETE, &[], as_user)?;
                    }
                    MergePlanActionKind::DoNothing => {}
                }
            }
            ("MERGE", 0, Cow::Borrowed(&[]))
        }
    };
    if n.op != ModifyOp::Insert && n.rowid_slot.is_none() {
        return Err(PgError::internal("UPDATE/DELETE ModifyTable without a rowid slot"));
    }
    if mode != 0 {
        perm::require_columns(&b.cx.se, oid, mode, &columns, as_user)?;
    }
    epq::check_publications(&b.cx.se, n)?;
    if let Some(spec) = &n.insert
        && let Some(conflict) = &spec.on_conflict
            && let ConflictPlanAction::DoUpdate { assignments, .. } = &conflict.action {
                let assigned: Vec<i16> = assignments.iter().map(|(attnum, _)| *attnum).collect();
                perm::require_relation_privilege_as(&b.cx.se, oid, acl_mode::UPDATE, &assigned, as_user)?;
            }
    if !b.cx.se.options.explain_only {
        crate::temp::check_not_other_temp(&b.cx.se.env, oid, "access")?;
    }
    // PG `ExecCheckXactReadOnly`: a read-only transaction may still write its temporary tables.
    let temp_target = b.cx.se.env.snapshot().relation(oid).is_some_and(|r| r.persistence == Persistence::Temp);
    if temp_target && !b.cx.se.options.explain_only {
        b.cx.se.guc.temp_buffers_used();
    }
    // It asks for the rights the statement needs: a MERGE whose actions all do nothing only reads.
    let writes = n.merge.as_ref().is_none_or(|m| m.actions.iter().any(|a| !matches!(a.kind, MergePlanActionKind::DoNothing)));
    if writes && !temp_target && !b.cx.se.options.explain_only {
        // PG `ExecCheckXactReadOnly` names the whole statement (`CreateCommandName` of the top plan), so a
        // data-modifying CTE under a SELECT is refused as `SELECT`.
        let top = match b.plan.kind {
            PlanKind::Select => "SELECT",
            PlanKind::Insert => "INSERT",
            PlanKind::Update => "UPDATE",
            PlanKind::Delete => "DELETE",
            PlanKind::Merge => "MERGE",
            PlanKind::Populate => command,
        };
        b.cx.txn.check_writable(top)?;
    }
    let (input, const_values) = if n.op == ModifyOp::Insert && b.stats.is_none() {
        if let NodeKind::ValuesScan(vs) = &n.input.kind {
            b.number();
            b.take_rewinds();
            if let Some(rows) = crate::node_scan::extract_const_values_rows(vs) {
                (None, Some(rows))
            } else {
                (Some(crate::node_scan::build_values_scan_draining(vs)), None)
            }
        } else {
            (Some(b.child(&n.input)?), None)
        }
    } else {
        (Some(b.child(&n.input)?), None)
    };
    let mut policy = match n.op {
        ModifyOp::Insert => EpqPolicy::default(),
        ModifyOp::Update | ModifyOp::Delete => epq_policy(&n.input)?,
        // MERGE re-checks its target row itself (`run_merge`, EvalPlanQual).
        ModifyOp::Merge => EpqPolicy { merge: true, ..EpqPolicy::default() },
    };
    policy.system.clone_from(&n.target_system);
    if matches!(n.op, ModifyOp::Update | ModifyOp::Delete)
        && policy.quals.is_none()
        && let Some(slot) = n.rowid_slot
    {
        let join = crate::recheck::Recheck::of_join(&n.input, slot as usize);
        if let Some(join) = &join {
            join.open(b)?;
        }
        policy.join = join.map(Rc::new);
    }
    // Anything else in the input row, a joined table's columns say, belongs to the version that was read.
    if !policy.members.is_empty() && n.input.width() != b.table_desc(oid)?.ncols() + 1 + policy.system.len() {
        policy.members.clear();
    }
    let is_full_table_seq_scan = matches!(
        &n.input.kind,
        NodeKind::SeqScan(s)
            if s.table.oid == oid
                && s.with_rowid
                && s.filter.is_none()
                && s.tid.is_none()
                && s.sample.is_none()
    );
    Ok(Box::new(ModifyTableOp {
        part,
        op: n.op,
        target: n.target.clone(),
        temp_target,
        is_full_table_seq_scan,
        input,
        const_values,
        rowid_slot: n.rowid_slot,
        insert: n.insert.clone(),
        carried: crate::carried::slots(&n.input.out),
        update: n.update.clone(),
        returning: n.returning.clone(),
        returning_extra_from: n.returning_extra_from,
        returning_versions: n.returning_versions,
        returning_system: n.returning_system.clone(),
        returning_routed_system: n.returning_routed_system,
        returning_routed_old_system: n.returning_routed_old_system,
        merge: n.merge.clone(),
        policy,
        started: false,
        streaming: false,
        progress: None,
        affected: 0,
        queue: VecDeque::new(),
        merge_tuples: None,
    }))
}

impl RowSource for ModifyTableOp {
    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        if !self.started || (self.queue.is_empty() && self.progress.is_some()) {
            // Pushed even when empty, to hide the checks of a statement this one is nested in.
            ex.cx.stmt.wco.push((self.target.table.oid, self.target.wco.clone()));
            ex.cx.stmt.written.push((self.target.table.oid, self.written_columns()));
            let outer = ex.cx.txn.set_temp_writes(self.temp_target);
            let part = ex.cx.stmt.trigger_stats.as_mut().map(|s| s.enter(self.part));
            let result = self.advance(ex);
            if let (Some(stats), Some(part)) = (&mut ex.cx.stmt.trigger_stats, part) {
                stats.enter(part);
            }
            ex.cx.txn.set_temp_writes(outer);
            ex.cx.stmt.written.pop();
            ex.cx.stmt.wco.pop();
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

    fn scan_counters(&self) -> ScanCounters {
        ScanCounters { merge_tuples: self.merge_tuples, ..ScanCounters::default() }
    }
}

#[cfg(test)]
mod tests {
    use super::merge::{input_slot_mut, rowid_of};
    use super::*;
    use pgarbor_plan::plan::{FilterNode, OutCol, ResultNode, SeqScan, TableRef};
    use pgarbor_sql::ir::ExprKind;
    use pgarbor_types::TypeId;

    fn bool_expr(v: bool) -> BoundExpr {
        BoundExpr { kind: ExprKind::Const(Datum::Bool(v)), ty: TypeId::of(16), collation: 0 }
    }

    fn seq_scan(filter: Option<BoundExpr>, with_rowid: bool) -> PlanNode {
        let table = TableRef {
            check_as: None,
            select_cols: Vec::new(),
            select_acl: None,
            oid: 16400,
            schema: "public".to_string(),
            name: "t".to_string(),
            alias: "t".to_string(),
            ncols: 1,
            col_types: vec![TypeId::of(23)],
        };
        let out = vec![OutCol { name: "a".to_string(), ty: TypeId::of(23) }];
        PlanNode::new(NodeKind::SeqScan(SeqScan { table, filter, with_rowid, system: Vec::new(), needed: vec![true], sample: None, tid: None }), out)
    }

    fn filter_over(input: PlanNode, pred: BoundExpr) -> PlanNode {
        let out = input.out.clone();
        PlanNode::new(NodeKind::Filter(Box::new(FilterNode { input, predicate: pred, gate: false })), out)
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
        let res = PlanNode::new(NodeKind::Result(ResultNode { exprs: vec![], one_time_filter: None, unscanned: Vec::new() }), vec![]);
        assert!(epq_policy(&res).unwrap().quals.is_none());
    }

    #[test]
    fn epq_scan_without_rowid_has_no_quals() {
        assert!(epq_policy(&seq_scan(None, false)).unwrap().quals.is_none());
    }

    #[test]
    fn rowid_of_reads_ctid_and_null() {
        let row = vec![Datum::Int4(1), pgarbor_types::tid::from_rowid(1000).unwrap(), Datum::Null];
        assert_eq!(rowid_of(&row, Some(1)).unwrap(), Some(1000));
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

    #[test]
    fn should_pull_input_streams_cte_insert_only_with_view_on_table() {
        assert!(should_pull_input(ModifyOp::Insert, true, true, RelKind::Table));
        assert!(!should_pull_input(ModifyOp::Insert, false, true, RelKind::Table));
        assert!(!should_pull_input(ModifyOp::Insert, true, false, RelKind::Table));
        assert!(!should_pull_input(ModifyOp::Insert, true, true, RelKind::View));
        assert!(should_pull_input(ModifyOp::Update, false, true, RelKind::Table));
        assert!(should_pull_input(ModifyOp::Update, false, true, RelKind::PartitionedTable));
        assert!(should_pull_input(ModifyOp::Delete, false, true, RelKind::PartitionedTable));
        assert!(should_pull_input(ModifyOp::Merge, false, true, RelKind::PartitionedTable));
        assert!(!should_pull_input(ModifyOp::Insert, false, true, RelKind::PartitionedTable));
        assert!(!should_pull_input(ModifyOp::Update, false, false, RelKind::PartitionedTable));
        assert!(should_pull_input(ModifyOp::Delete, false, true, RelKind::Table));
        assert!(should_pull_input(ModifyOp::Merge, false, true, RelKind::Table));
        assert!(!should_pull_input(ModifyOp::Update, true, false, RelKind::Table));
    }

    #[test]
    fn merge_restart_slot_out_of_layout_is_internal_error() {
        // EvalPlanQual writes target values into the input row by planner slot; a slot past the row's end
        // must be an internal error, never a panic.
        let mut row: Row = vec![Datum::Int8(1)];
        assert!(input_slot_mut(&mut row, 0).is_ok());
        assert!(input_slot_mut(&mut row, 3).is_err());
    }

    #[test]
    fn small_seen_dedups_inline_and_across_heap_spill() {
        let mut seen = SmallSeen::default();
        assert!(seen.insert((10, 1)));
        assert!(!seen.insert((10, 1)));
        assert!(seen.insert((10, 2)));
        assert!(seen.insert((10, 3)));
        assert!(seen.insert((10, 4)));
        assert!(matches!(seen, SmallSeen::Inline { len: 4, .. }));
        assert!(!seen.insert((10, 3)));
        assert!(seen.insert((10, 5)));
        assert!(matches!(seen, SmallSeen::Heap(_)));
        assert!(!seen.insert((10, 1)));
        assert!(!seen.insert((10, 5)));
        assert!(seen.insert((11, 1)));
    }
}
