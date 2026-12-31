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
    build_logical_slot, ensure_slot_absent, now_unix_ms, validate_create_opts, NewSlotParams,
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

fn ensure_slot_capacity(slots: &BTreeMap<String, LogicalSlot>, max_slots: Option<usize>) -> Result<()> {
    if let Some(limit) = max_slots
        && slots.len() >= limit
    {
        return Err(PgError::new(
            SqlState(*b"53400"),
            "all replication slots are in use",
        )
        .with_hint("Free one or increase max_replication_slots."));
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

    /// Create a logical replication slot after waiting for in-flight write transactions, enforcing
    /// an optional `max_replication_slots` ceiling (`53400`).
    pub fn create_slot_with_snapshot_and_limit(
        &self,
        engine: &Arc<Engine>,
        session: &SessionHandle,
        opts: &CreateSlotOptions,
        change_log: &LogicalChangeLog,
        timeout: Option<Duration>,
        max_slots: Option<usize>,
    ) -> Result<CreateSlotWithSnapshot> {
        validate_create_opts(opts)?;

        // Reject duplicates and capacity overflow early before waiting on writers.
        {
            let slots = self.lock();
            ensure_slot_absent(&slots, &opts.name)?;
            ensure_slot_capacity(&slots, max_slots)?;
        }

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

        // Re-check uniqueness and capacity under the slot map lock in case another caller raced.
        let mut slots = self.lock();
        ensure_slot_absent(&slots, &opts.name)?;
        ensure_slot_capacity(&slots, max_slots)?;
        slots.insert(opts.name.clone(), slot.clone());
        self.slot_count.store(slots.len(), Ordering::Release);
        Ok(CreateSlotWithSnapshot {
            result: CreateSlotResult { slot, consistent_point_lsn, snapshot_name },
            snapshot_owner,
        })
    }

    /// Create a logical replication slot after waiting for in-flight write transactions.
    pub fn create_slot_with_snapshot(
        &self,
        engine: &Arc<Engine>,
        session: &SessionHandle,
        opts: &CreateSlotOptions,
        change_log: &LogicalChangeLog,
        timeout: Option<Duration>,
    ) -> Result<CreateSlotWithSnapshot> {
        self.create_slot_with_snapshot_and_limit(engine, session, opts, change_log, timeout, None)
    }

    /// Create a logical replication slot without returning a snapshot-owner `Txn`, enforcing an
    /// optional `max_replication_slots` ceiling (`53400`).
    pub fn create_slot_with_limit(
        &self,
        engine: &Arc<Engine>,
        session: &SessionHandle,
        opts: &CreateSlotOptions,
        change_log: &LogicalChangeLog,
        timeout: Option<Duration>,
        max_slots: Option<usize>,
    ) -> Result<CreateSlotResult> {
        let mut created =
            self.create_slot_with_snapshot_and_limit(engine, session, opts, change_log, timeout, max_slots)?;
        if let Some(txn) = created.snapshot_owner.take() {
            let _ = txn.rollback();
        }
        Ok(created.result)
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
        self.create_slot_with_limit(engine, session, opts, change_log, timeout, None)
    }

    /// Create a logical replication slot owned directly by an existing `SessionShared`, enforcing
    /// an optional `max_replication_slots` ceiling (`53400`).
    pub fn create_slot_for_session_with_limit(
        &self,
        engine: &Arc<Engine>,
        session: &Arc<SessionShared>,
        opts: &CreateSlotOptions,
        change_log: &LogicalChangeLog,
        timeout: Option<Duration>,
        max_slots: Option<usize>,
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
        {
            let slots = self.lock();
            ensure_slot_absent(&slots, &opts.name)?;
            ensure_slot_capacity(&slots, max_slots)?;
        }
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
        ensure_slot_capacity(&slots, max_slots)?;
        slots.insert(opts.name.clone(), slot.clone());
        self.slot_count.store(slots.len(), Ordering::Release);
        Ok(CreateSlotResult { slot, consistent_point_lsn, snapshot_name: None })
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
        self.create_slot_for_session_with_limit(engine, session, opts, change_log, timeout, None)
    }

}

#[path = "logical_slots_ops.rs"]
mod logical_slots_ops;

#[cfg(test)]
#[path = "logical_slots_tests.rs"]
mod tests;
