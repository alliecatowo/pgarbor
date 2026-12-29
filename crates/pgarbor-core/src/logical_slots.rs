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
use pgarbor_common::time::{SystemTime, UNIX_EPOCH};
use pgarbor_common::{BranchId, CommitSeq, Oid, PgError, Result, SqlState};
use serde::{Deserialize, Serialize};

use crate::engine::Engine;
use crate::logical_changes::{
    commit_lsn_for_seq, LogicalChangeLog, LogicalCommitRecord, OriginFilter, WalLevel,
};
use crate::session::{Interrupts, SessionHandle, SessionShared};
use crate::txn::Txn;
use crate::types::{IsolationLevel, SessionId, TxnKind, TxnOptions};

/// Format version for persisted slot metadata.
pub const LOGICAL_SLOTS_VERSION: u8 = 1;

/// Default allowed logical decoding output plugins (matches `output_plugin_libraries` GUC).
pub const DEFAULT_OUTPUT_PLUGINS: &[&str] = &["pgoutput", "test_decoding"];

/// Poll interval while waiting for in-flight write transactions to finish on native targets.
#[cfg(not(target_arch = "wasm32"))]
const INFLIGHT_WAIT_POLL: Duration = Duration::from_millis(5);

fn now_unix_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// Reason a logical replication slot was permanently invalidated.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SlotInvalidationCause {
    /// Required change records exceeded `max_slot_wal_keep_size` and were removed.
    WalRemoved,
    /// The slot's branch was reset (`branch reset --at`), discarding its commit timeline.
    BranchReset,
    /// The slot's branch was deleted or purged.
    BranchDeleted,
}

impl SlotInvalidationCause {
    pub fn as_pg_str(self) -> &'static str {
        match self {
            SlotInvalidationCause::WalRemoved => "wal_removed",
            SlotInvalidationCause::BranchReset => "branch_reset",
            SlotInvalidationCause::BranchDeleted => "branch_deleted",
        }
    }
}

/// Mirror of `pg_replication_slots.wal_status`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SlotWalStatus {
    #[default]
    Reserved,
    Extended,
    Unreserved,
    Lost,
}

impl SlotWalStatus {
    pub fn as_pg_str(self) -> &'static str {
        match self {
            SlotWalStatus::Reserved => "reserved",
            SlotWalStatus::Extended => "extended",
            SlotWalStatus::Unreserved => "unreserved",
            SlotWalStatus::Lost => "lost",
        }
    }
}

/// State of a single logical replication slot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogicalSlot {
    pub name: String,
    pub plugin: String,
    pub branch: BranchId,
    /// Branch generation when the slot was created; mismatch indicates a reset.
    pub branch_generation: u64,
    pub database: Oid,
    pub temporary: bool,
    /// Owning session for temporary slots.
    pub owner_session: Option<i32>,
    /// Backend PID currently streaming this slot via `START_REPLICATION`.
    pub active_pid: Option<i32>,
    pub two_phase: bool,
    pub failover: bool,
    /// Oldest LSN whose change records must be retained for this slot.
    pub restart_lsn: u64,
    /// Latest LSN confirmed flushed/applied by the subscriber.
    pub confirmed_flush_lsn: u64,
    pub catalog_xmin: u64,
    pub consistent_commit_seq: CommitSeq,
    /// Exported snapshot identifier created with `CREATE_REPLICATION_SLOT ... EXPORT_SNAPSHOT`.
    pub exported_snapshot: Option<String>,
    pub invalidation: Option<SlotInvalidationCause>,
    pub wal_status: SlotWalStatus,
    pub created_unix_ms: u64,
}

impl LogicalSlot {
    pub fn is_invalidated(&self) -> bool {
        self.invalidation.is_some()
    }

    pub fn is_active(&self) -> bool {
        self.active_pid.is_some()
    }
}

/// Options for `CREATE_REPLICATION_SLOT ... LOGICAL`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreateSlotOptions {
    pub name: String,
    pub plugin: String,
    pub temporary: bool,
    pub two_phase: bool,
    pub failover: bool,
    pub export_snapshot: bool,
    pub wal_level: WalLevel,
    pub allowed_plugins: Vec<String>,
}

impl CreateSlotOptions {
    pub fn new(name: impl Into<String>, plugin: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            plugin: plugin.into(),
            temporary: false,
            two_phase: false,
            failover: false,
            export_snapshot: true,
            wal_level: WalLevel::Logical,
            allowed_plugins: DEFAULT_OUTPUT_PLUGINS.iter().map(|s| (*s).to_owned()).collect(),
        }
    }
}

/// Result of creating a logical replication slot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreateSlotResult {
    pub slot: LogicalSlot,
    pub consistent_point_lsn: u64,
    pub snapshot_name: Option<String>,
}

/// Slot creation result paired with the read-only transaction keeping the exported snapshot live.
pub struct CreateSlotWithSnapshot {
    pub result: CreateSlotResult,
    /// Keep alive while clients import `result.snapshot_name` via `SET TRANSACTION SNAPSHOT`.
    pub snapshot_owner: Option<Txn>,
}

/// Options for `START_REPLICATION SLOT ... LOGICAL`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StartReplicationOptions {
    pub slot_name: String,
    /// Start LSN (`0` resumes from `slot.confirmed_flush_lsn`).
    pub start_lsn: u64,
    pub origin_filter: OriginFilter,
    pub session_id: SessionId,
    pub plugin_options: Vec<(String, String)>,
}

/// Validate a replication slot name per PostgreSQL `ReplicationSlotValidateName`.
///
/// Names must be 1..=63 bytes and contain only lowercase ASCII letters, digits, or underscores.
pub fn validate_slot_name(name: &str) -> Result<()> {
    if name.is_empty() {
        return Err(PgError::new(
            SqlState::INVALID_NAME,
            "replication slot name must not be empty",
        ));
    }
    if name.len() > 63 {
        return Err(PgError::new(
            SqlState::NAME_TOO_LONG,
            format!("replication slot name \"{name}\" is too long"),
        )
        .with_detail("Replication slot names must be no longer than 63 bytes."));
    }
    if !name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_') {
        return Err(PgError::new(
            SqlState::INVALID_NAME,
            format!("replication slot name \"{name}\" contains invalid character"),
        )
        .with_detail(
            "Replication slot names may only contain lower case letters, numbers, and the underscore character.",
        ));
    }
    Ok(())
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
        validate_slot_name(&opts.name)?;
        if !opts.wal_level.records_logical_changes() {
            return Err(PgError::new(
                SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                "logical decoding requires \"wal_level\" >= \"logical\"",
            )
            .with_hint("Set \"wal_level\" to \"logical\" and try again."));
        }
        if opts.plugin.is_empty() {
            return Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                "logical decoding output plugin must not be empty",
            ));
        }
        if !opts.allowed_plugins.iter().any(|p| p == &opts.plugin) {
            return Err(PgError::new(
                SqlState::INSUFFICIENT_PRIVILEGE,
                format!("output plugin \"{}\" is not allowed", opts.plugin),
            )
            .with_hint("Check the \"output_plugin_libraries\" setting."));
        }

        // Reject duplicates early before waiting on writers.
        {
            let slots = self.lock();
            if slots.contains_key(&opts.name) {
                return Err(PgError::new(
                    SqlState::DUPLICATE_OBJECT,
                    format!("replication slot \"{}\" already exists", opts.name),
                ));
            }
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

        let slot = LogicalSlot {
            name: opts.name.clone(),
            plugin: opts.plugin.clone(),
            branch,
            branch_generation,
            database,
            temporary: opts.temporary,
            owner_session: opts.temporary.then_some(session.id().0),
            active_pid: None,
            two_phase: opts.two_phase,
            failover: opts.failover,
            restart_lsn: consistent_point_lsn,
            confirmed_flush_lsn: consistent_point_lsn,
            catalog_xmin: engine.oldest_xid(),
            consistent_commit_seq: consistent_seq,
            exported_snapshot: snapshot_name.clone(),
            invalidation: None,
            wal_status: SlotWalStatus::Reserved,
            created_unix_ms: now_unix_ms(),
        };

        // Re-check uniqueness under the slot map lock in case another caller raced during the wait.
        let mut slots = self.lock();
        if slots.contains_key(&opts.name) {
            return Err(PgError::new(
                SqlState::DUPLICATE_OBJECT,
                format!("replication slot \"{}\" already exists", opts.name),
            ));
        }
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
        if opts.export_snapshot {
            return Err(PgError::internal("create_slot_for_session does not support export_snapshot"));
        }
        if session.backend_xid().is_some() {
            return Err(PgError::new(
                SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                "cannot create logical replication slot in transaction that has performed writes",
            ));
        }
        validate_slot_name(&opts.name)?;
        if !opts.wal_level.records_logical_changes() {
            return Err(PgError::new(
                SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                "logical decoding requires \"wal_level\" >= \"logical\"",
            )
            .with_hint("Set \"wal_level\" to \"logical\" and try again."));
        }
        if opts.plugin.is_empty() {
            return Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                "logical decoding output plugin must not be empty",
            ));
        }
        if !opts.allowed_plugins.iter().any(|p| p == &opts.plugin) {
            return Err(PgError::new(
                SqlState::INSUFFICIENT_PRIVILEGE,
                format!("output plugin \"{}\" is not allowed", opts.plugin),
            )
            .with_hint("Check the \"output_plugin_libraries\" setting."));
        }
        {
            let slots = self.lock();
            if slots.contains_key(&opts.name) {
                return Err(PgError::new(
                    SqlState::DUPLICATE_OBJECT,
                    format!("replication slot \"{}\" already exists", opts.name),
                ));
            }
        }
        let branch = session.branch;
        let database = session.database_oid;
        self.wait_for_inflight_writers(engine, branch, database, session.id, &session.interrupts, timeout)?;
        let head = engine.branch_head(&branch, database)?;
        let consistent_seq = head.snapshot.commit_seq();
        let branch_generation = head.record.generation;
        let consistent_point_lsn = commit_lsn_for_seq(consistent_seq).max(change_log.latest_lsn(branch, database));
        let slot = LogicalSlot {
            name: opts.name.clone(),
            plugin: opts.plugin.clone(),
            branch,
            branch_generation,
            database,
            temporary: opts.temporary,
            owner_session: opts.temporary.then_some(session.id.0),
            active_pid: None,
            two_phase: opts.two_phase,
            failover: opts.failover,
            restart_lsn: consistent_point_lsn,
            confirmed_flush_lsn: consistent_point_lsn,
            catalog_xmin: engine.oldest_xid(),
            consistent_commit_seq: consistent_seq,
            exported_snapshot: None,
            invalidation: None,
            wal_status: SlotWalStatus::Reserved,
            created_unix_ms: now_unix_ms(),
        };
        let mut slots = self.lock();
        if slots.contains_key(&opts.name) {
            return Err(PgError::new(
                SqlState::DUPLICATE_OBJECT,
                format!("replication slot \"{}\" already exists", opts.name),
            ));
        }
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

/// Origin metadata inspected from a container directory and branch record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BranchOriginStatus {
    /// True if the branch was forked from another branch (`BranchRecord::parent.is_some()`).
    pub has_parent: bool,
    /// True if the container directory carries an `ExportOrigin` marker (exported/detached copy).
    pub is_exported_copy: bool,
    /// Current container `db_uuid` bytes.
    pub db_uuid: [u8; 16],
}

/// Inspect whether `branch` is a forked branch or lives inside an exported/copied container.
pub fn inspect_branch_origin(engine: &Engine, branch: BranchId) -> Result<BranchOriginStatus> {
    let snap = engine.container().snapshot();
    let dir = snap.directory();
    let rec = pgarbor_branches::directory::load_record(&dir, &branch)?
        .ok_or_else(|| pgarbor_branches::error::branch_id_not_found(&branch))?;
    let is_exported_copy = pgarbor_branches::directory::origin(&dir)?.is_some();
    Ok(BranchOriginStatus {
        has_parent: rec.parent.is_some(),
        is_exported_copy,
        db_uuid: *engine.container().db_uuid().as_bytes(),
    })
}

fn checksum32(bytes: &[u8]) -> u32 {
    let mut h: u32 = 0x811c_9dc5;
    for &b in bytes {
        h ^= u32::from(b);
        h = h.wrapping_mul(0x0100_0193);
    }
    h
}

/// Encode slot metadata into a versioned, checksummed byte slice.
pub fn encode_slots(slots: &[LogicalSlot]) -> Result<Vec<u8>> {
    let payload = serde_json::to_vec(slots)
        .map_err(|e| PgError::internal(format!("failed to encode logical replication slots: {e}")))?;
    let len = payload.len() as u32;
    let cksum = checksum32(&payload);
    let mut out = Vec::with_capacity(9usize.saturating_add(payload.len()));
    out.push(LOGICAL_SLOTS_VERSION);
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(&cksum.to_be_bytes());
    out.extend_from_slice(&payload);
    Ok(out)
}

/// Decode slot metadata from a versioned, checksummed byte slice (`XX001` on corruption).
pub fn decode_slots(bytes: &[u8]) -> Result<Vec<LogicalSlot>> {
    if bytes.len() < 9 {
        return Err(PgError::corruption("truncated logical slots header"));
    }
    let version = bytes[0];
    if version != LOGICAL_SLOTS_VERSION {
        return Err(PgError::corruption(format!("unsupported logical slots format version: {version}")));
    }
    let len = u32::from_be_bytes([bytes[1], bytes[2], bytes[3], bytes[4]]) as usize;
    let expected = u32::from_be_bytes([bytes[5], bytes[6], bytes[7], bytes[8]]);
    let rest = &bytes[9..];
    if rest.len() != len {
        return Err(PgError::corruption(format!(
            "logical slots length mismatch: header says {len}, got {}",
            rest.len()
        )));
    }
    let actual = checksum32(rest);
    if actual != expected {
        return Err(PgError::corruption(format!(
            "logical slots checksum mismatch: expected 0x{expected:08x}, got 0x{actual:08x}"
        )));
    }
    serde_json::from_slice(rest)
        .map_err(|e| PgError::corruption(format!("invalid logical slots payload: {e}")))
}
