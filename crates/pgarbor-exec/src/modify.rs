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
use pgarbor_core::locks::LockMode;
use pgarbor_core::WaitPolicy;
use pgarbor_plan::plan::{
    ConflictPlanAction, InsertSpec, MergePlanActionKind, MergeSpec, ModifyOp, ModifyTableNode, ModifyTarget, NodeKind,
    PlanKind, PlanNode, UpdateSpec,
};
use pgarbor_plan::explain_fmt::{MergeTuples, ScanCounters};
use pgarbor_sql::ir::MergeMatchKind;
use pgarbor_sql::ir::{BoundExpr, ExprKind};
use pgarbor_types::Datum;
use crate::rowstore::{self, RowLock};
use crate::rowver::Version;

use crate::build::BuildCtx;
use crate::dml_conflict::ConflictState;
use crate::dml_delete;
use crate::dml_insert;
use crate::dml_update::{self, EpqPolicy, MemberQuals};
use crate::error;
use crate::eval;
use crate::perm;
use crate::runtime::{Executor, Row, RowSource};
use crate::tabledesc::{table_desc, TableDesc};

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

/// Whether a constant condition shows that `node` produces no row.
fn returns_nothing(node: &PlanNode) -> bool {
    let is_false = |e: &BoundExpr| matches!(e.kind, ExprKind::Const(Datum::Bool(false) | Datum::Null));
    match &node.kind {
        NodeKind::Result(r) => r.one_time_filter.as_ref().is_some_and(is_false),
        NodeKind::Filter(f) => is_false(&f.predicate) || returns_nothing(&f.input),
        NodeKind::Project(p) => returns_nothing(&p.input),
        NodeKind::Append(a) => a.children.iter().all(returns_nothing),
        _ => scan_quals(node).is_some_and(|(_, quals, _)| quals.iter().any(is_false)),
    }
}

/// The tables whose rows `node` reads with their row identity, to change them.
fn target_scans(node: &PlanNode, out: &mut Vec<pgarbor_common::Oid>) {
    if returns_nothing(node) {
        return;
    }
    out.extend(scan_quals(node).map(|(table, ..)| table));
    node.children().into_iter().for_each(|child| target_scans(child, out));
}

/// PG `CheckValidResultRel`: every table the statement may update or delete rows of must be able to
/// replicate the change.
fn check_publications(se: &crate::context::SessionEnv, n: &ModifyTableNode) -> Result<()> {
    use pgarbor_catalog::publication_dml::{check_replica_identity, RowChange};
    let mut changes = Vec::new();
    match n.op {
        ModifyOp::Update => changes.push(RowChange::Update),
        ModifyOp::Delete => changes.push(RowChange::Delete),
        ModifyOp::Merge => {
            for action in n.merge.iter().flat_map(|m| &m.actions) {
                match action.kind {
                    MergePlanActionKind::Update(_) => changes.push(RowChange::Update),
                    MergePlanActionKind::Delete => changes.push(RowChange::Delete),
                    MergePlanActionKind::Insert { .. } | MergePlanActionKind::DoNothing => {}
                }
            }
        }
        ModifyOp::Insert => {
            let conflict = n.insert.as_ref().and_then(|i| i.on_conflict.as_ref());
            if conflict.is_some_and(|c| matches!(c.action, ConflictPlanAction::DoUpdate { .. })) {
                changes.push(RowChange::Update);
            }
        }
    }
    if changes.is_empty() {
        return Ok(());
    }
    let snap = se.env.snapshot();
    // An upsert changes rows of the table it names only: an inheritance child is not a result relation of
    // INSERT (PG `ExecInitModifyTable`). A partitioned target stores nothing itself; each leaf is checked when a
    // row is routed to it (`dml_insert`).
    let mut tables = vec![n.target.table.oid];
    let descend = !matches!(n.op, ModifyOp::Insert);
    let mut next = 0;
    while let Some(&table) = tables.get(next).filter(|_| descend) {
        next += 1;
        let children =
            if snap.is_partitioned(table) { snap.partition_children(table) } else { snap.inheritance_children(table) };
        for child in children {
            if !tables.contains(&child) {
                tables.push(child);
            }
        }
    }
    // An UPDATE or DELETE changes rows of the tables it scans for them: not those left out by ONLY, by pruning or
    // by a constant-false condition.
    if !matches!(n.op, ModifyOp::Insert) {
        let mut scanned = Vec::new();
        target_scans(&n.input, &mut scanned);
        tables.retain(|t| scanned.contains(t));
    }
    for table in tables {
        for &change in &changes {
            check_replica_identity(snap, table, change)?;
        }
    }
    Ok(())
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
    fn place<T>(&mut self, after: &mut Vec<T>, queued: usize) {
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
    check_publications(&b.cx.se, n)?;
    if let Some(spec) = &n.insert {
        if let Some(conflict) = &spec.on_conflict {
            if let ConflictPlanAction::DoUpdate { assignments, .. } = &conflict.action {
                let assigned: Vec<i16> = assignments.iter().map(|(attnum, _)| *attnum).collect();
                perm::require_relation_privilege_as(&b.cx.se, oid, acl_mode::UPDATE, &assigned, as_user)?;
            }
        }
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
        // Upgrade table lock to Exclusive (NoWait) so no concurrent writer can slip in between
        // count_prefix_range and delete_range or modify rows covered by RangeDelete without seeing
        // per-row locks; concurrent SELECT (AccessShare) readers remain unblocked.
        if !ex.txn().lock_relation(td.oid, LockMode::Exclusive, WaitPolicy::NoWait)? {
            return Ok(None);
        }

        let heap_start = td.oid.to_be_bytes();
        let heap_end = (td.oid + 1).to_be_bytes();
        let count = ex.txn().count_prefix_range(&heap_start, &heap_end)?;
        if count == 0 {
            ex.txn().unlock_relation(td.oid, LockMode::Exclusive)?;
        } else if count < 10_000 {
            ex.txn().unlock_relation(td.oid, LockMode::Exclusive)?;
            return Ok(None);
        } else {
            ex.txn().write_xid();
            ex.txn().delete_range(&heap_start, &heap_end)?;
            for idx in &td.indexes {
                let s = idx.oid.to_be_bytes();
                let e = (idx.oid + 1).to_be_bytes();
                ex.txn().delete_range(&s, &e)?;
            }
            let pos_lo = pgarbor_common::rowver::positions_key(td.oid);
            let pos_hi = pgarbor_common::rowver::positions_key(td.oid + 1);
            ex.txn().delete_range(&pos_lo, &pos_hi)?;
            let gap_lo = pgarbor_common::rowver::vacated_key(td.oid, 0);
            let gap_hi = pgarbor_common::rowver::vacated_key(td.oid + 1, 0);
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
            let (done, split, input_count) = run_merge(ex, &p.td, &self.target, spec, self.rowid_slot, (&self.policy.system, &self.returning_system, self.returning_routed_system, self.returning_routed_old_system), input_rows, pull_from, want_returning, &mut kept, &mut p.ticks)?;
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
                        crate::dml_inherit::update_member(ex, &p.td, &self.target, spec, &self.policy, input_row, member, rowid)?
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
                check_moved_system(ex, root, source, table, self.returning_routed_system, self.returning_routed_old_system)?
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
    fn advance(&mut self, ex: &mut Executor) -> Result<()> {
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
}

impl ModifyTableOp {
    /// The target columns the statement names as written (PG `ExecGetInsertedCols` and
    /// `ExecGetUpdatedCols`).
    fn written_columns(&self) -> Vec<i16> {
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

/// 21000 for a MERGE that updates or deletes the same target row twice (PG `ExecMergeMatched`).
pub(crate) fn merge_twice() -> PgError {
    PgError::new(pgarbor_common::SqlState::CARDINALITY_VIOLATION, "MERGE command cannot affect row a second time")
        .with_hint("Ensure that not more than one source row matches any one target row.")
}

/// Places in the counts [`run_merge`] returns.
const INSERTED: usize = 0;
const UPDATED: usize = 1;
const DELETED: usize = 2;

/// MERGE: classify each joined input row, run the first applicable WHEN action (plan.rs `MergeSpec`).
/// Returns the numbers of rows inserted, updated and deleted; RETURNING input rows go to `kept`.
///
/// READ COMMITTED EvalPlanQual (see [`lock_merge_target`]): when a concurrent transaction deleted the
/// target row, its source row is re-classified as NOT MATCHED BY TARGET; when it updated the row and
/// the join condition still holds on the latest version, the WHEN clauses run again over that version.
#[allow(clippy::too_many_arguments)]
fn run_merge(
    ex: &mut Executor,
    td: &crate::tabledesc::TableDesc,
    target: &ModifyTarget,
    spec: &MergeSpec,
    rowid_slot: Option<u32>,
    (target_system, returning_system, returning_routed_system, returning_routed_old_system): (&[(u32, i16)], &[i16], bool, bool),
    input_rows: Vec<Row>,
    mut pull_from: Option<&mut Box<dyn RowSource>>,
    want_returning: bool,
    kept: &mut Vec<Row>,
    ticks: &mut u32,
) -> Result<([u64; 3], u64, u64)> {
    let ncols = td.ncols();
    let marker = spec.source_marker_slot as usize;
    let mut touched: HashSet<(pgarbor_common::Oid, u64)> = HashSet::new();
    let mut conflict = ConflictState::default();
    let mut count = [0u64; 3];
    let mut split = 0u64;
    let mut input_count = 0u64;
    let both = [MergeMatchKind::NotMatchedBySource, MergeMatchKind::NotMatchedByTarget]
        .iter()
        .all(|kind| spec.actions.iter().any(|a| a.match_kind == *kind));
    // A view's rows have no rowid; its INSTEAD OF triggers carry out the changes, however often a row
    // is matched.
    let view = td.kind == pgarbor_catalog::model::RelKind::View;
    let view_row = |input: &[Datum]| -> Result<Vec<Datum>> {
        spec.target_slots
            .iter()
            .map(|slot| slot.and_then(|s| input.get(s as usize)).cloned())
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| PgError::internal("MERGE input lacks a view column"))
    };
    let nulls = vec![Datum::Null; ncols];
    let ret_row = |image: &[Datum], old: &[Datum], new: &[Datum], input: &[Datum], action: &str, table: pgarbor_common::Oid| -> Row {
        let mut r: Row = Vec::with_capacity(3 * ncols + input.len() + 3);
        r.extend_from_slice(image);
        r.extend_from_slice(old);
        r.extend_from_slice(new);
        r.extend_from_slice(input);
        r.push(Datum::Text(action.to_string()));
        for absent in [action == "INSERT", action == "DELETE"] {
            r.push(if absent { Datum::Null } else { Datum::Oid(table) });
        }
        r
    };
    // RETURNING also ends with the system columns of the row shown, of the old and of the new one.
    let with_system = |ex: &Executor, mut r: Row| -> Result<Row> {
        for which in [ex.shown_version(), Version::Old, Version::New] {
            ex.push_changed_columns(&mut r, which, returning_system)?;
        }
        Ok(r)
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
                if let Some(c) = &a.condition {
                    if !eval::eval_qual(ex, c, input_row)? {
                        continue;
                    }
                }
                match &a.kind {
                    MergePlanActionKind::DoNothing => {}
                    MergePlanActionKind::Update(u) if view => {
                        let old = view_row(input_row)?;
                        let new = dml_update::build_new_row(ex, td, target, u, &old, input_row)?;
                        if let Some(image) = crate::triggers::instead_of_row(ex.cx, td, Some(&old), Some(new))? {
                            crate::constraints::check_rls_wco(ex, td, &image, pgarbor_sql::ir::WcoKind::ViewCheck)?;
                            count[UPDATED] += 1;
                            ex.cx.stmt.rows_modified += 1;
                            if want_returning {
                                kept.push(with_system(ex, ret_row(&image, &old, &image, input_row, "UPDATE", td.oid))?);
                            }
                        }
                    }
                    MergePlanActionKind::Delete if view => {
                        let old = view_row(input_row)?;
                        if crate::triggers::instead_of_row(ex.cx, td, Some(&old), None)?.is_some() {
                            count[DELETED] += 1;
                            ex.cx.stmt.rows_modified += 1;
                            if want_returning {
                                kept.push(with_system(ex, ret_row(&old, &old, &nulls, input_row, "DELETE", td.oid))?);
                            }
                        }
                    }
                    MergePlanActionKind::Update(u) => {
                        let rowid = rowid.ok_or_else(|| PgError::internal("MERGE UPDATE without a target row"))?;
                        // As in PostgreSQL, a row this statement already wrote (a CTE) is an error too.
                        if touched.contains(&(member, rowid)) || ex.rt.modified_rows.contains_key(&(member, rowid)) {
                            return Err(merge_twice());
                        }
                        if member != td.oid {
                            let mtd = crate::tabledesc::table_desc(&*ex.cx, member)?;
                            rowstore::check_not_self_modified(ex, member, rowid, "updated")?;
                            let mode = dml_update::member_lock_mode(ex, td, &mtd, target, u, None)?;
                            let old = match lock_merge_target(ex, td, &mtd, spec, rowid_slot, target_system, input_row, rowid, has_source, mode, &mut pinned)? {
                                TargetLock::Current(img) => img,
                                TargetLock::Restart(next) => {
                                    restarted = Some(next);
                                    continue 'row;
                                }
                                TargetLock::Unjoined(latest) => {
                                    restarted = Some(latest);
                                    unjoined = true;
                                    continue 'row;
                                }
                            };
                            touched.insert((member, rowid));
                            let wco = Some(pgarbor_sql::ir::WcoKind::RlsMergeUpdate);
                            if let Some((_, old, stored_in, new_row)) = crate::dml_inherit::update_locked_member(ex, td, target, u, input_row, &mtd, rowid, old, wco)? {
                                count[UPDATED] += 1;
                                crate::triggers::record_change(ex.cx, td, TriggerEvent::Update, Some(&old), Some(&new_row));
                                mark_modified(ex, member, rowid)?;
                                if want_returning {
                                    check_moved_system(ex, td.oid, member, stored_in, returning_routed_system, returning_routed_old_system)?;
                                    kept.push(with_system(ex, ret_row(&new_row, &old, &new_row, input_row, "UPDATE", stored_in))?);
                                }
                            }
                            break 'row;
                        }
                        // PG `GetTupleForTrigger` always says "updated".
                        let change = if crate::triggers::has_row_before(ex.cx, td.oid, TriggerEvent::Update) { "updated" } else { "updated or deleted" };
                        rowstore::check_not_self_modified(ex, td.oid, rowid, change)?;
                        let mode = dml_update::update_lock_mode(ex, td, target, u, None)?;
                        let old = match lock_merge_target(ex, td, td, spec, rowid_slot, target_system, input_row, rowid, has_source, mode, &mut pinned)? {
                            TargetLock::Current(img) => img,
                            TargetLock::Restart(next) => {
                                restarted = Some(next);
                                continue 'row;
                            }
                            TargetLock::Unjoined(latest) => {
                                restarted = Some(latest);
                                unjoined = true;
                                continue 'row;
                            }
                        };
                        touched.insert((member, rowid));
                        crate::constraints::check_rls_wco(ex, td, &old, pgarbor_sql::ir::WcoKind::RlsMergeUpdate)?;
                        if let Some((stored, new_row)) = dml_update::update_locked(ex, td, target, u, input_row, rowid, old.clone(), "updated or deleted")? {
                            count[UPDATED] += 1;
                            crate::triggers::record_change(ex.cx, td, TriggerEvent::Update, Some(&stored), Some(&new_row));
                            mark_modified(ex, member, rowid)?;
                            if want_returning {
                                kept.push(with_system(ex, ret_row(&new_row, &old, &new_row, input_row, "UPDATE", td.oid))?);
                            }
                        }
                    }
                    MergePlanActionKind::Delete => {
                        let rowid = rowid.ok_or_else(|| PgError::internal("MERGE DELETE without a target row"))?;
                        if touched.contains(&(member, rowid)) || ex.rt.modified_rows.contains_key(&(member, rowid)) {
                            return Err(merge_twice());
                        }
                        if member != td.oid {
                            let mtd = crate::tabledesc::table_desc(&*ex.cx, member)?;
                            dml_delete::check_before_delete(ex, &mtd, rowid, "deleted")?;
                            let old = match lock_merge_target(ex, td, &mtd, spec, rowid_slot, target_system, input_row, rowid, has_source, LockMode::ForUpdate, &mut pinned)? {
                                TargetLock::Current(img) => img,
                                TargetLock::Restart(next) => {
                                    restarted = Some(next);
                                    continue 'row;
                                }
                                TargetLock::Unjoined(latest) => {
                                    restarted = Some(latest);
                                    unjoined = true;
                                    continue 'row;
                                }
                            };
                            touched.insert((member, rowid));
                            let wco = Some(pgarbor_sql::ir::WcoKind::RlsMergeDelete);
                            if let Some((_, old)) = crate::dml_inherit::delete_locked_member(ex, td, &mtd, rowid, &old, wco)? {
                                count[DELETED] += 1;
                                crate::triggers::record_change(ex.cx, td, TriggerEvent::Delete, Some(&old), None);
                                mark_modified(ex, member, rowid)?;
                                if want_returning {
                                    kept.push(with_system(ex, ret_row(&old, &old, &nulls, input_row, "DELETE", member))?);
                                }
                            }
                            break 'row;
                        }
                        dml_delete::check_before_delete(ex, td, rowid, "updated or deleted")?;
                        let existing = match lock_merge_target(ex, td, td, spec, rowid_slot, target_system, input_row, rowid, has_source, LockMode::ForUpdate, &mut pinned)? {
                            TargetLock::Current(img) => img,
                            TargetLock::Restart(next) => {
                                restarted = Some(next);
                                continue 'row;
                            }
                            TargetLock::Unjoined(latest) => {
                                restarted = Some(latest);
                                unjoined = true;
                                continue 'row;
                            }
                        };
                        touched.insert((member, rowid));
                        crate::constraints::check_rls_wco(ex, td, &existing, pgarbor_sql::ir::WcoKind::RlsMergeDelete)?;
                        if dml_delete::apply_delete(ex, td, rowid, &existing, "updated or deleted")? {
                            count[DELETED] += 1;
                            crate::triggers::record_change(ex.cx, td, TriggerEvent::Delete, Some(&existing), None);
                            mark_modified(ex, member, rowid)?;
                            if want_returning {
                                kept.push(with_system(ex, ret_row(&existing, &existing, &nulls, input_row, "DELETE", td.oid))?);
                            }
                        }
                    }
                    MergePlanActionKind::Insert { values, spec: ins } => {
                        let vals = eval::eval_exprs(ex, values, input_row)?;
                        if let Some(inserted) = dml_insert::insert_input_row(ex, td, ins, &vals, &mut conflict)? {
                            count[INSERTED] += 1;
                            crate::triggers::record_change(ex.cx, td, TriggerEvent::Insert, None, Some(&inserted.row));
                            if want_returning {
                                if returning_routed_system {
                                    check_routed_system(ex, td.oid, inserted.table)?;
                                }
kept.push(with_system(ex, ret_row(&inserted.row, &nulls, &inserted.row, input_row, "INSERT", inserted.table))?);
                            }
                        }
                    }
                }
                break 'row;
            }
            break 'row;
        }
        // PG `ExecMerge`: after the target row's NOT MATCHED BY SOURCE action, the source row is
        // NOT MATCHED BY TARGET.
        if unjoined {
            split += u64::from(both);
            let input_row = null_target(spec, rowid_slot, target_system, restarted.as_deref().unwrap_or(&source_row))?;
            for a in spec.actions.iter().filter(|a| a.match_kind == MergeMatchKind::NotMatchedByTarget) {
                if let Some(c) = &a.condition {
                    if !eval::eval_qual(ex, c, &input_row)? {
                        continue;
                    }
                }
                if let MergePlanActionKind::Insert { values, spec: ins } = &a.kind {
                    let vals = eval::eval_exprs(ex, values, &input_row)?;
                    if let Some(inserted) = dml_insert::insert_input_row(ex, td, ins, &vals, &mut conflict)? {
                        count[INSERTED] += 1;
                        crate::triggers::record_change(ex.cx, td, TriggerEvent::Insert, None, Some(&inserted.row));
                        if want_returning {
                            if returning_routed_system {
                                    check_routed_system(ex, td.oid, inserted.table)?;
                                }
kept.push(with_system(ex, ret_row(&inserted.row, &nulls, &inserted.row, &input_row, "INSERT", inserted.table))?);
                        }
                    }
                }
                break;
            }
        }
    }
    Ok((count, split, input_count))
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

/// Lock the target row `rowid`, which is in `mtd` (`td` or a member of it), for a WHEN action and classify the outcome under READ COMMITTED.
/// Images are in the layout of `mtd`, input rows in that of `td`. `pinned` holds the latest image once a restart has locked the row, so that lock is not taken again;
/// an action that needs a stronger one (a DELETE after a non-key UPDATE) still upgrades it.
/// REPEATABLE READ / SERIALIZABLE raise the 40001 error inside `lock_row`.
#[allow(clippy::too_many_arguments)]
fn lock_merge_target(
    ex: &mut Executor,
    td: &TableDesc,
    mtd: &TableDesc,
    spec: &MergeSpec,
    rowid_slot: Option<u32>,
    target_system: &[(u32, i16)],
    input_row: &[Datum],
    rowid: u64,
    has_source: bool,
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
            Ok(TargetLock::Restart(null_target(spec, rowid_slot, target_system, input_row)?))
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
            let shown = crate::partition::convert_row(mtd, td, &latest);
            let mut row = input_row.to_vec();
            for (attnum, slot) in spec.target_slots.iter().enumerate() {
                if let Some(slot) = slot {
                    *input_slot_mut(&mut row, *slot)? = shown.get(attnum).cloned().unwrap_or(Datum::Null);
                }
            }
            rowstore::mark_locked(ex, mtd.oid, rowid, mode)?;
            ex.refresh_system_columns(&mut row, mtd.oid, rowid, target_system)?;
            // A matched source row must still join the latest version; an absent source has no join to re-check.
            if has_source {
                if let Some(on) = &spec.on_condition {
                    if !eval::eval_qual(ex, on, &row)? {
                        *pinned = Some((mode, latest));
                        return Ok(TargetLock::Unjoined(row));
                    }
                }
            }
            *pinned = Some((mode, latest));
            Ok(TargetLock::Restart(row))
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
fn input_slot_mut(row: &mut Row, slot: u32) -> Result<&mut Datum> {
    row.get_mut(slot as usize).ok_or_else(|| PgError::internal("MERGE input row is shorter than its layout"))
}

/// Target rowid of an input row: `Ok(None)` for a NULL rowid slot (no target row).
fn rowid_of(input: &[Datum], slot: Option<u32>) -> Result<Option<u64>> {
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
    let scan = below_filters(input, &mut filters);
    if let Some((_, quals, _)) = scan_quals(scan) {
        return Ok(EpqPolicy { quals: Some(finish_quals(quals, &filters)), ..EpqPolicy::default() });
    }
    let children = match &scan.kind {
        NodeKind::Append(a) => a.children.as_slice(),
        // The only member that is left.
        NodeKind::Project(_) => std::slice::from_ref(scan),
        _ => &[],
    };
    let members: Vec<_> = children.iter().filter_map(|child| member_quals(child, &filters)).collect();
    Ok(EpqPolicy { members, ..EpqPolicy::default() })
}

fn below_filters<'a>(mut node: &'a PlanNode, filters: &mut Vec<&'a BoundExpr>) -> &'a PlanNode {
    while let NodeKind::Filter(f) = &node.kind {
        filters.push(&f.predicate);
        node = &f.input;
    }
    node
}

/// The table of a scan that returns row ids, its conditions, and the system columns it returns.
fn scan_quals(node: &PlanNode) -> Option<(pgarbor_common::Oid, Vec<BoundExpr>, Vec<i16>)> {
    let (table, with_rowid, mut quals, filter, system) = match &node.kind {
        NodeKind::SeqScan(s) => (s.table.oid, s.with_rowid, s.tid.iter().map(|t| t.cond()).collect(), &s.filter, &s.system),
        NodeKind::BitmapHeapScan(s) => (s.table.oid, s.with_rowid, s.recheck.clone(), &s.filter, &s.system),
        NodeKind::IndexScan(s) => (s.table.oid, s.with_rowid, s.index_cond.clone(), &s.filter, &s.system),
        _ => return None,
    };
    quals.extend(filter.clone());
    with_rowid.then(|| (table, quals, system.clone()))
}

/// The conditions on the rows `child` returns, a scan of one inheritance member whose rows a projection
/// turns into the target's layout. `above`: those on the rows of all members.
fn member_quals(child: &PlanNode, above: &[&BoundExpr]) -> Option<(pgarbor_common::Oid, MemberQuals)> {
    let mut above = above.to_vec();
    let mut own = Vec::new();
    let mut scan = below_filters(child, &mut above);
    if let NodeKind::Project(p) = &scan.kind {
        scan = below_filters(&p.input, &mut own);
    }
    let (table, quals, system) = scan_quals(scan)?;
    Some((table, MemberQuals { scan: finish_quals(quals, &own), system, above: finish_quals(Vec::new(), &above) }))
}

/// Append the filter predicates (collected top-down) to the scan quals, innermost first.
fn finish_quals(mut quals: Vec<BoundExpr>, filters_top_down: &[&BoundExpr]) -> Vec<BoundExpr> {
    for pred in filters_top_down.iter().rev() {
        quals.push((*pred).clone());
    }
    quals
}

/// Note that a data-modifying part of the running query wrote a row, and what it left there.
fn mark_modified(ex: &mut Executor, table: pgarbor_common::Oid, rowid: u64) -> Result<()> {
    let left = row_image(ex, table, rowid)?;
    ex.rt.modified_rows.insert((table, rowid), left);
    Ok(())
}

fn row_image(ex: &Executor, table: pgarbor_common::Oid, rowid: u64) -> Result<Option<Vec<u8>>> {
    Ok(ex.cx.txn.get(&crate::rowstore::row_key(table, rowid))?.map(|v| v.to_vec()))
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

#[cfg(test)]
mod tests {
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
fn check_moved_system(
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
