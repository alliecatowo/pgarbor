//! Logical replication slot lifecycle (`docs/design/next-generation.md` §6, R3/R4).
//!
//! Models PostgreSQL 18.7 `src/backend/replication/slot.c`, `logical.c`, and `walsender.c`:
//! - `CREATE_REPLICATION_SLOT ... LOGICAL <plugin>`: validates name, `wal_level = logical`,
//!   plugin allow-list (`output_plugin_libraries`), waits for currently in-flight write
//!   transactions on `(branch, database)` to finish, captures the consistent start point, and
//!   optionally exports a consistent snapshot (`Txn::export_snapshot`).
//! - `DROP_REPLICATION_SLOT`: refuses active slots (`55006`) and unknown slots (`42704`).
//! - `START_REPLICATION SLOT ... LOGICAL`: refuses invalidated (`55000`) and busy (`55006`) slots,
//!   reads ordered per-commit records from [`LogicalChangeLog`] with optional origin filtering.
//! - `max_slot_wal_keep_size` invalidation (`WalRemoved` / `SlotWalStatus::Lost`).
//! - Branch reset/delete invalidation (`BranchReset` / `BranchDeleted`) and generation checks.
//!
//! Synchronous, no async runtime, wasm32-compatible.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

#[cfg(not(target_arch = "wasm32"))]
use pgarbor_common::time::Instant;
use pgarbor_common::{BranchId, Oid, PgError, Result, SqlState};

#[path = "logical_slots_store.rs"]
mod logical_slots_store;
use logical_slots_store::{
    build_logical_slot, ensure_slot_absent, validate_create_opts, NewSlotParams,
};
pub use logical_slots_store::{
    decode_slots, encode_slots, inspect_branch_origin, validate_slot_name, BranchOriginStatus,
    CreateSlotOptions, CreateSlotResult, LogicalSlot, SlotInvalidationCause, SlotWalStatus,
    StartReplicationOptions, DEFAULT_OUTPUT_PLUGINS, LOGICAL_SLOTS_VERSION,
};

use crate::engine::Engine;
use crate::logical_changes::{commit_lsn_for_seq, LogicalChangeLog, LogicalCommitRecord};
use crate::session::{Interrupts, SessionHandle, SessionShared};
use crate::txn::Txn;
use crate::types::{IsolationLevel, SessionId, TxnKind, TxnOptions};

/// Poll interval while waiting for in-flight write transactions to finish on native targets.
#[cfg(not(target_arch = "wasm32"))]
const INFLIGHT_WAIT_POLL: Duration = Duration::from_millis(5);

/// Slot creation result paired with the read-only transaction keeping the exported snapshot live.
pub struct CreateSlotWithSnapshot {
    pub result: CreateSlotResult,
    /// Keep alive while clients import `result.snapshot_name` via `SET TRANSACTION SNAPSHOT`.
    pub snapshot_owner: Option<Txn>,
}

/// Return the PIDs of other sessions (including prepared-transaction stand-ins) on
/// `(branch, database)` that hold an active write XID.
fn inflight_writers(engine: &Engine, branch: BranchId, database: Oid, caller: SessionId) -> Vec<SessionId> {
    let mut active = Vec::new();
    engine.for_each_transaction_session(|session| {
        if session.id == caller || session.branch != branch || session.database_oid != database {
            return;
        }
        let activity = session.activity.lock().unwrap_or_else(PoisonError::into_inner);
        if activity.backend_xid.is_some() {
            active.push(session.id);
        }
    });
    active
}

fn ensure_no_write_xid(session: &SessionShared) -> Result<()> {
    if session.backend_xid().is_some() {
        return Err(PgError::new(
            SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
            "cannot create logical replication slot in transaction that has performed writes",
        ));
    }
    Ok(())
}

fn ensure_temp_session_active(engine: &Engine, session: &Arc<SessionShared>, temporary: bool) -> Result<()> {
    if temporary && !engine.sessions().get(session.id).is_some_and(|s| Arc::ptr_eq(&s, session)) {
        return Err(PgError::new(
            SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
            "cannot create temporary replication slot for an inactive session",
        ));
    }
    Ok(())
}

/// In-process coordinator for logical replication slots.
#[derive(Debug, Default)]
pub struct LogicalSlotManager {
    slots: Mutex<BTreeMap<String, LogicalSlot>>,
    slot_count: AtomicUsize,
    #[cfg(not(target_arch = "wasm32"))]
    waiters: AtomicUsize,
    #[cfg(not(target_arch = "wasm32"))]
    wait_mu: Mutex<u64>,
    #[cfg(not(target_arch = "wasm32"))]
    wait_cv: std::sync::Condvar,
}

impl LogicalSlotManager {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, BTreeMap<String, LogicalSlot>> {
        self.slots.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Lock-free fast-path check for whether any logical replication slot exists.
    pub fn has_slots(&self) -> bool {
        self.slot_count.load(Ordering::Acquire) > 0
    }

    /// Current number of registered logical replication slots.
    pub fn len(&self) -> usize {
        self.slot_count.load(Ordering::Acquire)
    }

    /// True when no logical replication slots are registered.
    pub fn is_empty(&self) -> bool {
        !self.has_slots()
    }

    /// Wake any `create_slot` call waiting for in-flight write transactions to finish.
    pub fn notify_writer_finished(&self) {
        #[cfg(not(target_arch = "wasm32"))]
        {
            // Pairs with waiter's `SeqCst` increment before checking `inflight_writers`.
            std::sync::atomic::fence(Ordering::SeqCst);
            if self.waiters.load(Ordering::Acquire) == 0 {
                return;
            }
            let mut seq = self.wait_mu.lock().unwrap_or_else(PoisonError::into_inner);
            *seq = seq.wrapping_add(1);
            self.wait_cv.notify_all();
        }
    }

    /// Wait until no other session on `(branch, database)` holds an in-flight write XID.
    ///
    /// Checks `interrupts` on every cycle and fails with `57014` if `timeout` elapses first.
    pub fn wait_for_inflight_writers(
        &self,
        engine: &Engine,
        branch: BranchId,
        database: Oid,
        caller: SessionId,
        interrupts: &Interrupts,
        timeout: Option<Duration>,
    ) -> Result<()> {
        interrupts.check()?;
        let writers = inflight_writers(engine, branch, database, caller);
        if writers.is_empty() {
            return Ok(());
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = timeout;
            Err(PgError::new(
                SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                format!("cannot wait for {} in-flight write transaction(s) on single-threaded target", writers.len()),
            ))
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            struct WaiterGuard<'a>(&'a AtomicUsize);
            impl Drop for WaiterGuard<'_> {
                fn drop(&mut self) { self.0.fetch_sub(1, Ordering::SeqCst); }
            }
            let _waiter_guard = { self.waiters.fetch_add(1, Ordering::SeqCst); WaiterGuard(&self.waiters) };
            let deadline = timeout.and_then(|d| Instant::now().checked_add(d));
            loop {
                interrupts.check()?;
                let seen_seq = *self.wait_mu.lock().unwrap_or_else(PoisonError::into_inner);
                let writers = inflight_writers(engine, branch, database, caller);
                if writers.is_empty() { return Ok(()); }
                let wait_for = match deadline {
                    Some(dl) => {
                        let now = Instant::now();
                        if now >= dl {
                            return Err(PgError::new(
                                SqlState::QUERY_CANCELED,
                                format!("timed out waiting for {} in-flight write transaction(s) while creating replication slot", writers.len()),
                            ));
                        }
                        dl.saturating_duration_since(now).min(INFLIGHT_WAIT_POLL)
                    }
                    None => INFLIGHT_WAIT_POLL,
                };
                let guard = self.wait_mu.lock().unwrap_or_else(PoisonError::into_inner);
                if *guard == seen_seq { let _ = self.wait_cv.wait_timeout(guard, wait_for); }
            }
        }
    }

    /// Create a logical replication slot after waiting for in-flight write transactions.
    ///
    /// When `opts.export_snapshot` is true, returns a read-only REPEATABLE READ `Txn` holding the
    /// exported snapshot alive in [`CreateSlotWithSnapshot::snapshot_owner`].
    pub fn create_slot_with_snapshot(
        &self,
        engine: &Arc<Engine>,
        session: &SessionHandle,
        opts: &CreateSlotOptions,
        change_log: &LogicalChangeLog,
        timeout: Option<Duration>,
    ) -> Result<CreateSlotWithSnapshot> {
        validate_create_opts(opts)?;

        // Reject duplicates early before waiting on writers.
        ensure_slot_absent(&self.lock(), &opts.name)?;

        let shared = session.shared();
        let branch = shared.branch;
        let database = shared.database_oid;

        // Wait for every currently running write transaction on this (branch, database) to finish
        // so the exported snapshot and start LSN match PostgreSQL's consistent-point contract.
        self.wait_for_inflight_writers(engine, branch, database, session.id(), &shared.interrupts, timeout)?;

        // Establish a consistent point and optionally export its snapshot.
        let mut snapshot_owner = None;
        let mut snapshot_name = None;
        let (consistent_seq, branch_generation) = if opts.export_snapshot {
            let mut txn = engine.begin(
                session,
                &TxnOptions {
                    kind: TxnKind::Explicit,
                    isolation: IsolationLevel::RepeatableRead,
                    read_only: true,
                    deferrable: false,
                },
            )?;
            txn.begin_statement()?;
            let exported_id = txn.export_snapshot()?;
            // Derive consistent_point_lsn from the exact exported snapshot S1 so commits in
            // (S1, S2] are never skipped between snapshot export and slot creation.
            let seq = txn
                .snapshot
                .as_ref()
                .map(|s| s.commit_seq)
                .ok_or_else(|| PgError::internal("exported snapshot missing commit_seq"))?;
            let generation = txn.generation;
            snapshot_name = Some(exported_id);
            snapshot_owner = Some(txn);
            (seq, generation)
        } else {
            let head = engine.branch_head(&branch, database)?;
            (head.snapshot.commit_seq(), head.record.generation)
        };

        let engine_lsn = commit_lsn_for_seq(consistent_seq);
        let log_lsn = change_log.latest_lsn(branch, database);
        let consistent_point_lsn = engine_lsn.max(log_lsn);

        let slot = build_logical_slot(NewSlotParams {
            opts,
            branch,
            branch_generation,
            database,
            owner_session: session.id().0,
            consistent_point_lsn,
            catalog_xmin: engine.oldest_xid(),
            consistent_commit_seq: consistent_seq,
            exported_snapshot: snapshot_name.clone(),
        });

        // Re-check uniqueness under the slot map lock in case another caller raced during the wait.
        let mut slots = self.lock();
        ensure_slot_absent(&slots, &opts.name)?;
        slots.insert(opts.name.clone(), slot.clone());
        self.slot_count.store(slots.len(), Ordering::Release);
        Ok(CreateSlotWithSnapshot {
            result: CreateSlotResult { slot, consistent_point_lsn, snapshot_name },
            snapshot_owner,
        })
    }

    /// Create a logical replication slot without returning a long-lived snapshot-owner `Txn`.
    pub fn create_slot(
        &self,
        engine: &Arc<Engine>,
        session: &SessionHandle,
        opts: &CreateSlotOptions,
        change_log: &LogicalChangeLog,
        timeout: Option<Duration>,
    ) -> Result<CreateSlotResult> {
        let mut created = self.create_slot_with_snapshot(engine, session, opts, change_log, timeout)?;
        if let Some(txn) = created.snapshot_owner.take() {
            let _ = txn.rollback();
        }
        Ok(created.result)
    }

    /// Create a logical replication slot owned directly by an existing `SessionShared` without
    /// registering an ephemeral internal `SessionHandle` (SQL `pg_create_logical_replication_slot`).
    pub fn create_slot_for_session(
        &self,
        engine: &Arc<Engine>,
        session: &Arc<SessionShared>,
        opts: &CreateSlotOptions,
        change_log: &LogicalChangeLog,
        timeout: Option<Duration>,
    ) -> Result<CreateSlotResult> {
        if opts.failover {
            return Err(PgError::unimplemented(
                "REPL-FAILOVER",
                "failover logical replication slots are not supported",
            ));
        }
        if opts.export_snapshot {
            return Err(PgError::unimplemented(
                "REPL-EXPORT-SNAPSHOT",
                "export_snapshot is not supported by create_slot_for_session",
            ));
        }
        ensure_no_write_xid(session)?;
        validate_create_opts(opts)?;
        ensure_slot_absent(&self.lock(), &opts.name)?;
        ensure_temp_session_active(engine, session, opts.temporary)?;
        let branch = session.branch;
        let database = session.database_oid;
        self.wait_for_inflight_writers(engine, branch, database, session.id, &session.interrupts, timeout)?;
        session.interrupts.check()?;
        ensure_no_write_xid(session)?;
        let head = engine.branch_head(&branch, database)?;
        let consistent_seq = head.snapshot.commit_seq();
        let branch_generation = head.record.generation;
        let consistent_point_lsn = commit_lsn_for_seq(consistent_seq).max(change_log.latest_lsn(branch, database));
        let slot = build_logical_slot(NewSlotParams {
            opts,
            branch,
            branch_generation,
            database,
            owner_session: session.id.0,
            consistent_point_lsn,
            catalog_xmin: engine.oldest_xid(),
            consistent_commit_seq: consistent_seq,
            exported_snapshot: None,
        });
        let mut slots = self.lock();
        session.interrupts.check()?;
        ensure_no_write_xid(session)?;
        ensure_temp_session_active(engine, session, opts.temporary)?;
        ensure_slot_absent(&slots, &opts.name)?;
        slots.insert(opts.name.clone(), slot.clone());
        self.slot_count.store(slots.len(), Ordering::Release);
        Ok(CreateSlotResult { slot, consistent_point_lsn, snapshot_name: None })
    }

    /// Drop a logical replication slot (`DROP_REPLICATION_SLOT`), optionally scoped to `branch`.
    pub fn drop_slot_on_branch(
        &self,
        name: &str,
        requester: Option<SessionId>,
        branch: Option<BranchId>,
    ) -> Result<LogicalSlot> {
        let mut slots = self.lock();
        let Some(existing) = slots.get(name) else {
            return Err(PgError::new(
                SqlState::UNDEFINED_OBJECT,
                format!("replication slot \"{name}\" does not exist"),
            ));
        };
        if let Some(b) = branch
            && existing.branch != b
        {
            return Err(PgError::new(
                SqlState::UNDEFINED_OBJECT,
                format!("replication slot \"{name}\" does not exist"),
            ));
        }
        if let Some(pid) = existing.active_pid
            && requester.is_none_or(|r| r.0 != pid)
        {
            return Err(PgError::new(
                SqlState::OBJECT_IN_USE,
                format!("replication slot \"{name}\" is active for PID {pid}"),
            ));
        }
        let removed = slots
            .remove(name)
            .ok_or_else(|| PgError::new(SqlState::UNDEFINED_OBJECT, format!("replication slot \"{name}\" does not exist")))?;
        self.slot_count.store(slots.len(), Ordering::Release);
        Ok(removed)
    }

    /// Drop a logical replication slot (`DROP_REPLICATION_SLOT`).
    pub fn drop_slot(&self, name: &str, requester: Option<SessionId>) -> Result<LogicalSlot> {
        self.drop_slot_on_branch(name, requester, None)
    }

    /// Drop temporary slots owned by `session_id` (called on session disconnect).
    pub fn drop_temp_slots_for_session(&self, session_id: SessionId) -> Vec<String> {
        let mut slots = self.lock();
        let to_drop: Vec<String> = slots
            .iter()
            .filter(|(_, s)| s.temporary && s.owner_session == Some(session_id.0))
            .map(|(name, _)| name.clone())
            .collect();
        for name in &to_drop {
            slots.remove(name);
        }
        self.slot_count.store(slots.len(), Ordering::Release);
        for slot in slots.values_mut() {
            if slot.active_pid == Some(session_id.0) {
                slot.active_pid = None;
            }
        }
        to_drop
    }

    /// Begin streaming from a logical replication slot (`START_REPLICATION SLOT ... LOGICAL`).
    ///
    /// Marks the slot active for `opts.session_id` and returns all ordered commit records after
    /// the effective start LSN that match `opts.origin_filter`.
    pub fn start_replication(
        &self,
        opts: &StartReplicationOptions,
        change_log: &LogicalChangeLog,
    ) -> Result<(LogicalSlot, Vec<LogicalCommitRecord>)> {
        let snapshot_slot = {
            let mut slots = self.lock();
            let Some(slot) = slots.get_mut(&opts.slot_name) else {
                return Err(PgError::new(
                    SqlState::UNDEFINED_OBJECT,
                    format!("replication slot \"{}\" does not exist", opts.slot_name),
                ));
            };
            if let Some(cause) = slot.invalidation {
                let detail = match cause {
                    SlotInvalidationCause::WalRemoved => {
                        "This slot has been invalidated because it exceeded the maximum reserved size."
                    }
                    SlotInvalidationCause::BranchReset => {
                        "This slot has been invalidated because its branch was reset."
                    }
                    SlotInvalidationCause::BranchDeleted => {
                        "This slot has been invalidated because its branch was deleted."
                    }
                };
                return Err(PgError::new(
                    SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                    format!("can no longer get changes from replication slot \"{}\"", slot.name),
                )
                .with_detail(detail));
            }
            if let Some(pid) = slot.active_pid
                && pid != opts.session_id.0
            {
                return Err(PgError::new(
                    SqlState::OBJECT_IN_USE,
                    format!("replication slot \"{}\" is active for PID {pid}", slot.name),
                ));
            }
            slot.active_pid = Some(opts.session_id.0);
            slot.clone()
        };

        let effective_start = if opts.start_lsn == 0 {
            snapshot_slot.confirmed_flush_lsn
        } else {
            opts.start_lsn
        };
        let commits = change_log.commits_since(
            snapshot_slot.branch,
            snapshot_slot.database,
            effective_start,
            opts.origin_filter,
        );
        Ok((snapshot_slot, commits))
    }

    /// Release an active streaming session from `name`.
    pub fn stop_replication(&self, name: &str, session_id: SessionId) -> Result<()> {
        let mut slots = self.lock();
        let Some(slot) = slots.get_mut(name) else {
            return Err(PgError::new(
                SqlState::UNDEFINED_OBJECT,
                format!("replication slot \"{name}\" does not exist"),
            ));
        };
        if slot.active_pid == Some(session_id.0) {
            slot.active_pid = None;
        }
        Ok(())
    }

    /// Monotonically advance `confirmed_flush_lsn` (and optionally `restart_lsn`) on `name`.
    pub fn advance_confirmed_flush(
        &self,
        name: &str,
        confirmed_flush_lsn: u64,
        restart_lsn: Option<u64>,
    ) -> Result<LogicalSlot> {
        let mut slots = self.lock();
        let Some(slot) = slots.get_mut(name) else {
            return Err(PgError::new(
                SqlState::UNDEFINED_OBJECT,
                format!("replication slot \"{name}\" does not exist"),
            ));
        };
        if let Some(cause) = slot.invalidation {
            return Err(PgError::new(
                SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                format!(
                    "cannot advance invalidated replication slot \"{}\" ({})",
                    slot.name,
                    cause.as_pg_str()
                ),
            ));
        }
        if confirmed_flush_lsn > slot.confirmed_flush_lsn {
            slot.confirmed_flush_lsn = confirmed_flush_lsn;
        }
        if let Some(new_restart) = restart_lsn {
            let capped = new_restart.min(slot.confirmed_flush_lsn);
            if capped > slot.restart_lsn {
                slot.restart_lsn = capped;
            }
        }
        Ok(slot.clone())
    }

    /// Enforce `max_slot_wal_keep_size` (in bytes; negative = unlimited, matching PG default `-1`).
    ///
    /// Slots whose retained change bytes exceed the cap are invalidated with
    /// [`SlotInvalidationCause::WalRemoved`] and transition to [`SlotWalStatus::Lost`].
    pub fn enforce_max_slot_wal_keep_size(
        &self,
        max_slot_wal_keep_size_bytes: i64,
        change_log: &LogicalChangeLog,
    ) -> Vec<(String, SlotInvalidationCause)> {
        let mut invalidated = Vec::new();
        let mut slots = self.lock();
        for slot in slots.values_mut() {
            if slot.is_invalidated() {
                continue;
            }
            if max_slot_wal_keep_size_bytes < 0 {
                slot.wal_status = SlotWalStatus::Reserved;
                continue;
            }
            let limit = max_slot_wal_keep_size_bytes as u64;
            let retained = change_log.retained_bytes_since(slot.branch, slot.database, slot.restart_lsn);
            if retained > limit {
                slot.invalidation = Some(SlotInvalidationCause::WalRemoved);
                slot.wal_status = SlotWalStatus::Lost;
                slot.exported_snapshot = None;
                slot.active_pid = None;
                invalidated.push((slot.name.clone(), SlotInvalidationCause::WalRemoved));
            } else if retained == limit {
                slot.wal_status = SlotWalStatus::Extended;
            } else {
                slot.wal_status = SlotWalStatus::Reserved;
            }
        }
        invalidated
    }

    /// Invalidate all logical slots on `branch` (called on branch reset or deletion) and clear
    /// retained change records for that branch.
    pub fn invalidate_branch(
        &self,
        branch: BranchId,
        cause: SlotInvalidationCause,
        change_log: &LogicalChangeLog,
    ) -> Vec<String> {
        let mut invalidated = Vec::new();
        {
            let mut slots = self.lock();
            for slot in slots.values_mut() {
                if slot.branch == branch && !slot.is_invalidated() {
                    slot.invalidation = Some(cause);
                    slot.wal_status = SlotWalStatus::Lost;
                    slot.exported_snapshot = None;
                    slot.active_pid = None;
                    invalidated.push(slot.name.clone());
                }
            }
        }
        change_log.invalidate_branch(branch);
        invalidated
    }

    /// Detect a changed branch generation (e.g. after `branch reset --at`) and invalidate stale slots.
    pub fn check_branch_generation(
        &self,
        branch: BranchId,
        current_generation: u64,
        change_log: &LogicalChangeLog,
    ) -> Vec<String> {
        let mut stale = Vec::new();
        {
            let mut slots = self.lock();
            for slot in slots.values_mut() {
                if slot.branch == branch
                    && !slot.is_invalidated()
                    && slot.branch_generation != current_generation
                {
                    slot.invalidation = Some(SlotInvalidationCause::BranchReset);
                    slot.wal_status = SlotWalStatus::Lost;
                    slot.exported_snapshot = None;
                    slot.active_pid = None;
                    stale.push(slot.name.clone());
                }
            }
        }
        if !stale.is_empty() {
            change_log.invalidate_branch(branch);
        }
        stale
    }

    /// Fetch a snapshot of slot `name`, if it exists.
    pub fn get_slot(&self, name: &str) -> Option<LogicalSlot> {
        self.lock().get(name).cloned()
    }

    /// List all slots, optionally filtered to a single branch.
    pub fn list_slots(&self, branch_filter: Option<BranchId>) -> Vec<LogicalSlot> {
        self.lock()
            .values()
            .filter(|s| branch_filter.is_none_or(|b| s.branch == b))
            .cloned()
            .collect()
    }

    /// Minimum `restart_lsn` among non-invalidated slots on `(branch, database)`.
    pub fn min_restart_lsn(&self, branch: BranchId, database: Oid) -> Option<u64> {
        self.lock()
            .values()
            .filter(|s| s.branch == branch && s.database == database && !s.is_invalidated())
            .map(|s| s.restart_lsn)
            .min()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{EngineOptions, SessionRequest};
    use pgarbor_branches::{CreateOptions, CreateSource};
    use pgarbor_common::KvWrite;
    use pgarbor_storage::{MemVfs, SyncMode};

    fn test_engine() -> Arc<Engine> {
        let opts = EngineOptions { vfs: Some(Arc::new(MemVfs::new())), sync: SyncMode::Off, ..Default::default() };
        Engine::create(std::path::Path::new("/test/logical_slots.pga"), &opts).unwrap()
    }

    fn slot_opts(name: &str, temporary: bool) -> CreateSlotOptions {
        let mut opts = CreateSlotOptions::new(name, "pgoutput");
        opts.temporary = temporary;
        opts.export_snapshot = false;
        opts
    }

    #[test]
    fn create_slot_for_session_rejects_active_write_xid() {
        let e = test_engine();
        let req = SessionRequest::embedded("main");
        let s = e.attach_session(&req).unwrap();
        let mut txn = e.begin(&s, &TxnOptions { kind: TxnKind::Explicit, ..Default::default() }).unwrap();
        txn.begin_statement().unwrap();
        txn.kv("INSERT").put(b"k", b"v").unwrap();
        txn.request_xid();
        assert!(s.shared().backend_xid().is_some());

        let err = e
            .logical_slots()
            .create_slot_for_session(&e, s.shared(), &slot_opts("s_xid", false), e.logical_change_log(), Some(Duration::from_millis(50)))
            .unwrap_err();
        assert_eq!(err.sqlstate.code(), "55000");
        assert!(e.logical_slots().get_slot("s_xid").is_none());
        let _ = txn.rollback();
    }

    #[test]
    fn temp_slot_for_session_disappears_on_drop_and_cross_branch_drop_rejected() {
        let e = test_engine();
        let main_req = SessionRequest::embedded("main");
        let main_s = e.attach_session(&main_req).unwrap();
        let temp_res = e
            .logical_slots()
            .create_slot_for_session(&e, main_s.shared(), &slot_opts("tmp_slot", true), e.logical_change_log(), Some(Duration::from_millis(50)))
            .unwrap();
        assert_eq!(temp_res.slot.owner_session, Some(main_s.id().0));
        assert!(e.logical_slots().get_slot("tmp_slot").is_some());
        drop(main_s);
        assert!(e.logical_slots().get_slot("tmp_slot").is_none(), "temporary slot must drop with owning session");

        let main_s2 = e.attach_session(&main_req).unwrap();
        let main_branch = main_s2.shared().branch;
        e.logical_slots()
            .create_slot_for_session(&e, main_s2.shared(), &slot_opts("perm_main", false), e.logical_change_log(), Some(Duration::from_millis(50)))
            .unwrap();
        let other = e
            .create_branch("other", &CreateSource::branch("main"), &CreateOptions::default())
            .unwrap();
        let err = e.logical_slots().drop_slot_on_branch("perm_main", None, Some(other.id)).unwrap_err();
        assert_eq!(err.sqlstate.code(), "42704");
        assert!(e.logical_slots().get_slot("perm_main").is_some());
        e.logical_slots().drop_slot_on_branch("perm_main", None, Some(main_branch)).unwrap();
        assert!(e.logical_slots().get_slot("perm_main").is_none());
    }

    #[test]
    fn create_slot_for_session_rejects_failover_and_export_snapshot_0a000() {
        let e = test_engine();
        let s = e.attach_session(&SessionRequest::embedded("main")).unwrap();

        let mut failover_opts = slot_opts("s_failover", false);
        failover_opts.failover = true;
        let err = e
            .logical_slots()
            .create_slot_for_session(&e, s.shared(), &failover_opts, e.logical_change_log(), Some(Duration::from_millis(50)))
            .unwrap_err();
        assert_eq!(err.sqlstate.code(), "0A000");
        assert!(e.logical_slots().get_slot("s_failover").is_none());

        let mut export_opts = slot_opts("s_export", false);
        export_opts.export_snapshot = true;
        let err = e
            .logical_slots()
            .create_slot_for_session(&e, s.shared(), &export_opts, e.logical_change_log(), Some(Duration::from_millis(50)))
            .unwrap_err();
        assert_eq!(err.sqlstate.code(), "0A000");
        assert!(e.logical_slots().get_slot("s_export").is_none());
    }

    #[test]
    fn create_slot_for_session_rejects_dropped_temp_session() {
        let e = test_engine();
        let s = e.attach_session(&SessionRequest::embedded("main")).unwrap();
        let shared = Arc::clone(s.shared());
        drop(s);
        let err = e
            .logical_slots()
            .create_slot_for_session(&e, &shared, &slot_opts("orphan_tmp", true), e.logical_change_log(), Some(Duration::from_millis(50)))
            .unwrap_err();
        assert_eq!(err.sqlstate.code(), "55000");
        assert!(e.logical_slots().get_slot("orphan_tmp").is_none());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn create_slot_for_session_rejects_post_wait_write_xid_and_dup_race() {
        let e = test_engine();
        let req = SessionRequest::embedded("main");

        // Post-wait backend_xid check: caller acquires a write XID while waiting on another writer.
        let writer = e.attach_session(&req).unwrap();
        let mut wtxn = e.begin(&writer, &TxnOptions { kind: TxnKind::Explicit, ..Default::default() }).unwrap();
        wtxn.begin_statement().unwrap();
        wtxn.kv("INSERT").put(b"k1", b"v1").unwrap();
        wtxn.request_xid();

        let caller = e.attach_session(&req).unwrap();
        let caller_shared = Arc::clone(caller.shared());
        let e_bg = Arc::clone(&e);
        let handle = std::thread::spawn(move || {
            e_bg.logical_slots().create_slot_for_session(
                &e_bg,
                &caller_shared,
                &slot_opts("s_post_wait_xid", false),
                e_bg.logical_change_log(),
                Some(Duration::from_secs(2)),
            )
        });
        while e.logical_slots().waiters.load(Ordering::Acquire) == 0 {
            std::thread::yield_now();
        }
        let mut ctxn = e.begin(&caller, &TxnOptions { kind: TxnKind::Explicit, ..Default::default() }).unwrap();
        ctxn.begin_statement().unwrap();
        ctxn.kv("INSERT").put(b"k2", b"v2").unwrap();
        ctxn.request_xid();
        let _ = wtxn.rollback();
        e.logical_slots().notify_writer_finished();

        let err = handle.join().unwrap().unwrap_err();
        assert_eq!(err.sqlstate.code(), "55000");
        assert!(e.logical_slots().get_slot("s_post_wait_xid").is_none());
        let _ = ctxn.rollback();

        // Duplicate-slot race while waiting: another session registers the same slot name before waiter resumes.
        let writer2 = e.attach_session(&req).unwrap();
        let mut wtxn2 = e.begin(&writer2, &TxnOptions { kind: TxnKind::Explicit, ..Default::default() }).unwrap();
        wtxn2.begin_statement().unwrap();
        wtxn2.kv("INSERT").put(b"k3", b"v3").unwrap();
        wtxn2.request_xid();

        let caller2 = e.attach_session(&req).unwrap();
        let caller2_shared = Arc::clone(caller2.shared());
        let e_bg2 = Arc::clone(&e);
        let handle2 = std::thread::spawn(move || {
            e_bg2.logical_slots().create_slot_for_session(
                &e_bg2,
                &caller2_shared,
                &slot_opts("s_race", false),
                e_bg2.logical_change_log(),
                Some(Duration::from_secs(2)),
            )
        });
        while e.logical_slots().waiters.load(Ordering::Acquire) == 0 {
            std::thread::yield_now();
        }
        let racer_slot = build_logical_slot(NewSlotParams {
            opts: &slot_opts("s_race", false),
            branch: caller2.shared().branch,
            branch_generation: 0,
            database: caller2.shared().database_oid,
            owner_session: writer2.id().0,
            consistent_point_lsn: 1,
            catalog_xmin: 1,
            consistent_commit_seq: pgarbor_common::CommitSeq(1),
            exported_snapshot: None,
        });
        e.logical_slots().lock().insert("s_race".to_string(), racer_slot);
        let _ = wtxn2.rollback();
        e.logical_slots().notify_writer_finished();

        let err2 = handle2.join().unwrap().unwrap_err();
        assert_eq!(err2.sqlstate.code(), "42710");
        assert_eq!(e.logical_slots().get_slot("s_race").unwrap().consistent_commit_seq.0, 1);
    }
}
