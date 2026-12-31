//! Transaction block state machine and transaction-control statements (lease API-06, north-star).
//! PG: `access/transam/xact.c` (`BeginTransactionBlock`, `EndTransactionBlock`,
//! `UserAbortTransactionBlock`, `BeginImplicitTransactionBlock`, `EndImplicitTransactionBlock`,
//! `DefineSavepoint`, `ReleaseSavepoint`, `RollbackToSavepoint`), `tcop/postgres.c`
//! (`exec_simple_query`), all oracle-verified on PG 18.6.
//!
//! ## States ([`BlockState`])
//! | state | PG name | meaning |
//! |---|---|---|
//! | `Idle` | TBLOCK_DEFAULT | no core transaction (`Session::txn == None`) |
//! | `Started` | TBLOCK_STARTED | a transaction exists for ONE top-level statement (autocommit) |
//! | `ImplicitBlock` | TBLOCK_IMPLICIT_INPROGRESS | several statements of one Query string (or pipelined extended-protocol statements) share one transaction without BEGIN |
//! | `InBlock` | TBLOCK_INPROGRESS | after BEGIN (savepoint depth lives in the core `Txn`) |
//! | `Failed` | TBLOCK_ABORT | an error happened inside an explicit block; only ROLLBACK, ROLLBACK TO SAVEPOINT, COMMIT (rolls back) and END/ABORT are accepted, everything else: 25P02 `current transaction is aborted, commands ignored until end of transaction block` |
//! `Session::txn_status()` maps Idle/Started/ImplicitBlock -> `I`, InBlock -> `T`, Failed -> `E`.
//!
//! ## Operations (all `impl Session`)
//! * [`Session::ensure_txn`]: `Idle` -> `Started`: `engine.begin(handle, &TxnOptions{kind: Implicit,
//!   ..guc_derive::txn_defaults})`, `guc.at_txn_start()`; other states unchanged.
//! * [`Session::begin_implicit_block`] / [`Session::end_implicit_block`]: `Started` <-> `ImplicitBlock`
//!   (no-ops in other states). Called around each statement of a multi-statement Query string.
//! * [`Session::finish_command`]: end of a top-level command: `Started` -> commit (below) -> `Idle`;
//!   every other state unchanged.
//! * [`Session::abort_after_error`]: an error escaped a statement: `Started`/`ImplicitBlock` -> roll back
//!   -> `Idle`; `InBlock` -> `txn.mark_failed()` -> `Failed`; `Failed` stays. Always: discard portals only
//!   when the transaction is gone; `guc.at_txn_end(false)` when rolled back; `listen.at_abort()`.
//! * commit = `Txn::commit()` (`CommitOutcome::{Committed, RolledBack}`) then `guc.at_txn_end(true)`,
//!   `listen.at_commit(hub, pid)`, portals dropped, activity -> idle; a commit error is returned after
//!   the same cleanup as an abort.
//!
//! ## Transaction statements ([`Session::exec_transaction_stmt`], `TransactionStmt`)
//! (`txn_status` before -> behavior; tag in brackets; WARNINGs go to `pending_notices`)
//! * `BEGIN [modes]`: `Started`/`ImplicitBlock` -> `InBlock` (the already-started transaction becomes the
//!   explicit block even if statements already ran); modes: `Txn::set_isolation/set_read_only/
//!   set_deferrable` (errors 25001 `SET TRANSACTION ISOLATION LEVEL must be called before any query`
//!   etc. come from core). `InBlock`/`Failed`: WARNING 25001 `there is already a transaction in
//!   progress`, no state change. Tag `BEGIN`.
//! * `COMMIT [AND CHAIN]` (also END): `InBlock` -> commit -> `Idle` [`COMMIT`]; `Failed` -> rollback ->
//!   `Idle` [`ROLLBACK`]; `Started`/`ImplicitBlock` -> WARNING 25P01 `there is no transaction in
//!   progress`, then commit (everything the implicit block did is committed) -> `Idle` [`COMMIT`].
//!   `AND CHAIN` outside an explicit block: ERROR 25P01 `COMMIT AND CHAIN can only be used in
//!   transaction blocks`; inside: after ending, immediately begin a new `InBlock` transaction with the
//!   same isolation/read-only/deferrable.
//! * `ROLLBACK [AND CHAIN]` (also ABORT): `InBlock`/`Failed` -> rollback -> `Idle`; `Started`/
//!   `ImplicitBlock` -> WARNING 25P01 `there is no transaction in progress` then rollback -> `Idle`.
//!   Tag `ROLLBACK`. Chain errors as for COMMIT (`ROLLBACK AND CHAIN can only be used in transaction
//!   blocks`).
//! * `SAVEPOINT name`: `InBlock` only (`Txn::savepoint`, `guc.at_savepoint`) [`SAVEPOINT`]; outside a block
//!   ERROR 25P01 `SAVEPOINT can only be used in transaction blocks`; `Failed` -> 25P02.
//! * `RELEASE [SAVEPOINT] name`: `InBlock` (`Txn::release_savepoint`, `guc.at_release`) [`RELEASE`]; unknown
//!   name 3B001 `savepoint "x" does not exist`; outside a block 25P01 `RELEASE SAVEPOINT can only be used in
//!   transaction blocks`; `Failed` -> 25P02.
//! * `ROLLBACK TO [SAVEPOINT] name`: `InBlock` or `Failed` (`Txn::rollback_to_savepoint`, `guc.
//!   at_rollback_to`; a Failed block becomes `InBlock` again) [`ROLLBACK`]; unknown name 3B001; outside a
//!   block 25P01 `ROLLBACK TO SAVEPOINT can only be used in transaction blocks`.
//! * `SET TRANSACTION modes`: applies `Txn::set_*` to the CURRENT transaction; in `Started` (autocommit
//!   statement) additionally WARNING 25P01 `SET TRANSACTION can only be used in transaction blocks`;
//!   no warning in `ImplicitBlock`/`InBlock`. Tag `SET`.
//! * `SET SESSION CHARACTERISTICS AS TRANSACTION modes`: updates `default_transaction_isolation`,
//!   `default_transaction_read_only`, `default_transaction_deferrable` (session scope). Tag `SET`.
//!
//! `SET LOCAL` warns (25P01) only in state `Started`. `SAVEPOINT` uses `require_transaction_block`, `LOCK` `require_any_block`,
//! `VACUUM`/`DISCARD ALL`/`CREATE DATABASE` use `prevent_in_transaction_block`.
//! Statements other than ROLLBACK / ROLLBACK TO / COMMIT / END / ABORT in `Failed` fail with 25P02 BEFORE
//! they are bound (`check_statement_allowed`).
use pgarbor_exec::{cursors, large_object};
use pgarbor_common::{PgError, Result, Severity, SqlState};
use pgarbor_core::{CommitOutcome, IsolationLevel, Txn, TxnKind, TxnOptions};
use pgarbor_exec::after;
use pgarbor_catalog::persist::keys;
use pgarbor_catalog::model::ObjKind;
use pgarbor_common::KvRead;
use pgarbor_exec::error::is_catalog_retry;
use pgarbor_sql::ir::{BoundStatement, IsolationLevel as SqlIsolation, TransactionStmt, TxnModes};

use crate::guc::GucTable;
use crate::run_stmt::MAX_CATALOG_ATTEMPTS;
use crate::session::Session;
use crate::session_utility::identity_slots;
use crate::types::StatementResult;

#[path = "txn_block_stmts.rs"]
mod txn_block_stmts;

/// 25P02 for a statement that a failed block does not accept (module docs).
fn failed_block_err() -> PgError {
    PgError::new(
        SqlState::IN_FAILED_SQL_TRANSACTION,
        "current transaction is aborted, commands ignored until end of transaction block",
    )
}

/// 25000 when an operation needs the core transaction and none exists (internal state invariant).
fn no_txn_err() -> PgError {
    PgError::new(SqlState::INVALID_TRANSACTION_STATE, "no transaction in progress")
}

/// Command-complete result with a bare tag.
fn command(tag: &str) -> StatementResult {
    StatementResult::Command { tag: tag.to_string() }
}

/// Command tag of COMMIT / ROLLBACK ends: a COMMIT of a failed block reports `ROLLBACK` (PG).
fn tag_for(outcome: CommitOutcome) -> &'static str {
    match outcome {
        CommitOutcome::Committed { .. } => "COMMIT",
        CommitOutcome::RolledBack => "ROLLBACK",
    }
}

/// Map the SQL-level isolation level of a statement to the core level.
fn core_isolation(level: SqlIsolation) -> IsolationLevel {
    match level {
        SqlIsolation::ReadUncommitted => IsolationLevel::ReadUncommitted,
        SqlIsolation::ReadCommitted => IsolationLevel::ReadCommitted,
        SqlIsolation::RepeatableRead => IsolationLevel::RepeatableRead,
        SqlIsolation::Serializable => IsolationLevel::Serializable,
    }
}

/// `on` / `off` spelling of a boolean GUC value.
fn on_off(v: bool) -> String {
    if v {
        "on".to_string()
    } else {
        "off".to_string()
    }
}

/// Apply the modes of `BEGIN` / `SET TRANSACTION` to a core transaction (the core raises the
/// 25001 / 25006 errors for late or illegal changes).
fn apply_modes(txn: &mut Txn, modes: &TxnModes) -> Result<()> {
    if let Some(level) = modes.isolation {
        txn.set_isolation(core_isolation(level))?;
    }
    if let Some(read_only) = modes.read_only {
        txn.set_read_only(read_only)?;
    }
    if let Some(deferrable) = modes.deferrable {
        txn.set_deferrable(deferrable)?;
    }
    Ok(())
}

/// Explicit-block options carrying the characteristics of an existing core transaction (used by
/// `AND CHAIN`).
fn characteristics(txn: &Txn) -> TxnOptions {
    TxnOptions {
        kind: TxnKind::Explicit,
        isolation: txn.isolation(),
        read_only: txn.is_read_only(),
        deferrable: txn.is_deferrable(),
    }
}

/// Transaction block state (module docs).
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockState {
    Idle,
    Started,
    ImplicitBlock,
    InBlock,
    Failed,
}

/// True for the statements a failed block still accepts: COMMIT, END, ROLLBACK, ABORT, ROLLBACK TO
/// SAVEPOINT (COMMIT/END/ABORT/ROLLBACK map to `TransactionStmt::{Commit, Rollback}`).
pub fn allowed_in_failed_block(stmt: &BoundStatement) -> bool {
    matches!(
        stmt,
        BoundStatement::Transaction(
            TransactionStmt::Commit { .. }
                | TransactionStmt::Rollback { .. }
                | TransactionStmt::RollbackToSavepoint(_)
                | TransactionStmt::PrepareTransaction(_)
        )
    )
}

impl Session {
    /// `Idle` -> `Started` (module docs).
    pub(crate) fn ensure_txn(&mut self) -> Result<()> {
        self.ensure_txn_with(|defaults| defaults)
    }

    /// [`Self::ensure_txn`] with what `options` makes of the session's defaults.
    fn ensure_txn_with(&mut self, options: impl FnOnce(TxnOptions) -> TxnOptions) -> Result<()> {
        if self.block != BlockState::Idle {
            return Ok(());
        }
        // Session defaults (GUC-derived) for an implicit transaction (xact.c StartTransactionCommand).
        let defaults = crate::ctx_build::cached_txn_defaults(&self.handle, &self.guc)?;
        let opts = TxnOptions { kind: TxnKind::Implicit, ..options(defaults) };
        let txn = self.db.engine().begin(&self.handle, &opts)?;
        // If this fails the new transaction is dropped (its locks are released by `Drop`).
        self.guc.at_txn_start()?;
        let sample_rate = self.stmt_log_config().transaction_sample_rate;
        self.txn_sampled.set(crate::stmt_log::sample_rate(&self.log_rng, sample_rate));
        self.txn = Some(txn);
        self.block = BlockState::Started;
        Ok(())
    }

    /// Commit (or roll back) the core transaction and do the per-end cleanup: portals dropped,
    /// LISTEN/NOTIFY applied (commit) or discarded (abort), GUC level ended. A commit first runs the
    /// postponed constraint checks, and is a rollback if one fails. The block becomes `Idle` before
    /// anything else can fail.
    pub(crate) fn end_transaction(&mut self, commit: bool) -> Result<CommitOutcome> {
        let checked = if commit { self.prepare_commit() } else { Ok(()) };
        let ended = self.end_core_transaction(commit && checked.is_ok(), &[]);
        checked?;
        ended.map(|(outcome, _)| outcome)
    }

    pub(crate) fn commit_branch_apply(&mut self, merges: &[pgarbor_core::sequence::SequenceMerge]) -> Result<u64> {
        let checked = self.prepare_commit();
        let ended = self.end_core_transaction(checked.is_ok(), merges);
        checked?;
        let (outcome, merged) = ended?;
        match outcome {
            CommitOutcome::Committed { .. } => Ok(merged),
            CommitOutcome::RolledBack => Err(PgError::internal("branch apply transaction rolled back")),
        }
    }

    /// What a transaction still has to do before it commits. The query of a held cursor may cause more
    /// deferred events. A failed block has nothing to do: its commit is a rollback.
    fn prepare_commit(&mut self) -> Result<()> {
        if self.block == BlockState::Failed {
            return Ok(());
        }
        loop {
            self.run_deferred()?;
            if !self.hold_cursors()? {
                break;
            }
        }
        // Nothing uses the tables that ON COMMIT empties or drops any more.
        self.portals.clear();
        cursors::end_transaction(self.session_key());
        self.run_on_commit()
    }

    /// Fire the events the transaction postponed to its commit (xact.c `CommitTransaction`,
    /// `AfterTriggerFireDeferred`). A failed block has nothing to check: its commit is a rollback.
    fn run_deferred(&mut self) -> Result<()> {
        if self.block == BlockState::Failed || !self.deferred.has_pending() {
            return Ok(());
        }
        let mut attempt = 0;
        let queued = self.pending_notices.len();
        loop {
            attempt += 1;
            // Only the last attempt's notices are reported.
            self.pending_notices.truncate(queued);
            self.current_txn_mut()?.begin_statement()?;
            let env = self.refresh_env()?;
            let fired = self.with_exec("COMMIT", &env, Vec::new(), Vec::new(), |cx| after::fire_deferred(cx, true));
            match fired {
                Ok(((), side)) => {
                    self.pending_notices.extend(side.notices);
                    return Ok(());
                }
                Err(e) if attempt < MAX_CATALOG_ATTEMPTS && is_catalog_retry(&e) => continue,
                Err(e) => return Err(e),
            }
        }
    }

    /// `ON COMMIT` actions of temporary tables, after the deferred triggers (PG
    /// `PreCommit_on_commit_actions`). A transaction that wrote nothing has nothing to act on.
    fn run_on_commit(&mut self) -> Result<()> {
        if self.block == BlockState::Failed || !self.txn.as_ref().is_some_and(|t| t.has_written()) {
            return Ok(());
        }
        let mut attempt = 0;
        let queued = self.pending_notices.len();
        loop {
            attempt += 1;
            self.pending_notices.truncate(queued);
            match self.run_temp_action("COMMIT", pgarbor_exec::temp::on_commit) {
                Err(e) if attempt < MAX_CATALOG_ATTEMPTS && is_catalog_retry(&e) => continue,
                other => return other,
            }
        }
    }

    /// Run `action` on this session's temporary objects inside the open transaction. Nothing to do
    /// until the temporary namespace exists.
    pub(crate) fn run_temp_action(
        &mut self,
        tag: &'static str,
        action: fn(&mut pgarbor_exec::context::ExecContext) -> Result<()>,
    ) -> Result<()> {
        self.current_txn_mut()?.begin_statement()?;
        // Look the namespace up by itself first. A whole catalog built here would be thrown away: the commit
        // that follows changes its key, and the next statement builds another.
        let temp = keys::object_key(ObjKind::Namespace, self.temp_namespace_oid());
        if self.current_txn_mut()?.kv("SELECT").get(&temp)?.is_none() {
            return Ok(());
        }
        let env = self.refresh_env()?;
        let ((), side) = self.with_exec(tag, &env, Vec::new(), Vec::new(), action)?;
        self.pending_notices.extend(side.notices);
        Ok(())
    }

    /// Fire the `login` event triggers in a transaction of their own, before the client's first
    /// statement, reusing an already-fetched catalog snapshot. An error ends the connection.
    pub(crate) fn run_login_triggers_in(&mut self, snapshot: &pgarbor_catalog::CatalogSnapshot) -> Result<()> {
        if !snapshot.event_triggers().any(|t| t.event == "login") {
            return Ok(());
        }
        self.ensure_txn_with(|defaults| defaults)?;
        let ran = self.run_login_action();
        match ran {
            Ok(()) => self.end_core_transaction(true, &[]).map(drop),
            Err(e) => self.end_core_transaction(false, &[]).and(Err(e)),
        }
    }

    fn run_login_action(&mut self) -> Result<()> {
        self.current_txn_mut()?.begin_statement()?;
        let env = self.refresh_env()?;
        let ((), side) = self.with_exec("LOGIN", &env, Vec::new(), Vec::new(), pgarbor_exec::fire_login)?;
        self.pending_notices.extend(side.notices);
        Ok(())
    }

    /// Drop the temporary objects in a transaction of their own, when the branch has any namespace
    /// for this backend: at session end, and at session start for one a dead process left behind.
    /// Without `wait` nothing is waited for, and false says that they are still there.
    pub(crate) fn remove_temp_objects(&mut self, wait: bool) -> Result<bool> {
        let snapshot = self.committed_catalog()?;
        self.remove_temp_objects_in(&snapshot, wait)
    }

    /// [`Self::remove_temp_objects`] reusing an already-fetched catalog snapshot.
    pub(crate) fn remove_temp_objects_in(&mut self, snapshot: &pgarbor_catalog::CatalogSnapshot, wait: bool) -> Result<bool> {
        if snapshot.namespace(self.temp_namespace_oid()).is_none() {
            return Ok(true);
        }
        let action = match wait {
            true => pgarbor_exec::temp::drop_temp_objects,
            false => pgarbor_exec::temp::drop_temp_objects_if_free,
        };
        // What the session chose for its own transactions must not keep its objects alive.
        self.ensure_txn_with(|defaults| TxnOptions { isolation: IsolationLevel::ReadCommitted, read_only: false, ..defaults })?;
        let mut attempt = 0;
        let queued = self.pending_notices.len();
        let removed = loop {
            attempt += 1;
            self.pending_notices.truncate(queued);
            match self.run_temp_action("DISCARD TEMP", action) {
                // Another session changed the catalog in the meantime. The transaction keeps the
                // lock it waited for, so no further change gets in front of the next attempt.
                Err(e) if attempt < MAX_CATALOG_ATTEMPTS && is_catalog_retry(&e) => continue,
                other => break other,
            }
        };
        let removed = match removed {
            Ok(()) => self.end_core_transaction(true, &[]).map(drop),
            Err(e) => self.end_core_transaction(false, &[]).and(Err(e)),
        };
        match removed {
            Err(e) if !wait && e.sqlstate == SqlState::LOCK_NOT_AVAILABLE => Ok(false),
            other => other.map(|()| true),
        }
    }

    fn end_core_transaction(&mut self, commit: bool, merges: &[pgarbor_core::sequence::SequenceMerge]) -> Result<(CommitOutcome, u64)> {
        if commit {
            let tuning = self.plan_cache_guc_snapshot().commit_tuning();
            self.db.engine().set_session_commit_tuning(self.handle.id(), tuning);
        }
        self.block = BlockState::Idle;
        self.deferred = Default::default();
        let wrote = self.txn.as_ref().is_some_and(|t| t.has_written());
        let result = match self.txn.take() {
            Some(txn) => {
                if commit {
                    txn.commit_with_sequence_merges(merges)
                } else {
                    txn.rollback().map(|()| (CommitOutcome::RolledBack, 0))
                }
            }
            None => Ok((CommitOutcome::RolledBack, 0)),
        };
        let committed = matches!(result, Ok((CommitOutcome::Committed { .. }, _)));
        let cleanup = self.finish_transaction(committed, wrote);
        let outcome = result?;
        cleanup?;
        Ok(outcome)
    }

    /// Per-end cleanup shared by every transaction end (module docs).
    fn finish_transaction(&mut self, committed: bool, wrote: bool) -> Result<()> {
        self.txn_sampled.set(false);
        self.portals.clear();
        // The next transaction compares against its own committed catalog; until it reads one, the
        // cached env must not treat labels this transaction added as uncommitted.
        self.env = self.env.take().map(|env| env.with_committed(None));
        let pid = self.pid();
        large_object::end_transaction(pid);
        cursors::end_transaction(self.session_key());
        self.db.end_replayed_transaction(pid, committed);
        let committed_notifies = {
            let mut listen = self.listen.borrow_mut();
            if committed {
                let count = listen.notifies.len();
                self.db.inner.engine.stats().server().notify_queued(listen.notify_lengths());
                listen.at_commit(self.db.notify_hub(), pid);
                count
            } else {
                listen.at_abort();
                0
            }
        };
        if committed_notifies > 0 && self.guc.show("trace_notify").is_ok_and(|v| v == "on") {
            self.db.server_log(&format!("LOG:  {pid}: AtCommit_Notify: committed {committed_notifies} notification(s)"));
        }
        let res = self.revert_identity_with(!committed && wrote, |guc| guc.at_txn_end(committed));
        let tuning = self.plan_cache_guc_snapshot().commit_tuning();
        self.db.engine().set_session_commit_tuning(self.handle.id(), tuning);
        res
    }

    /// Run a GUC stack unwind and make the session act as the restored identity. When changes were
    /// discarded, what the catalog says about the role (`is_superuser`, memberships) is read again
    /// even if the identity is unchanged.
    fn revert_identity_with(&mut self, discarded_writes: bool, unwind: impl FnOnce(&GucTable) -> Result<()>) -> Result<()> {
        let before = identity_slots(&self.guc);
        // The unwind comes first: nothing may keep transaction-local settings alive.
        // A partly failed unwind may still have restored slots, so the identity follows either way.
        let unwound = unwind(&self.guc);
        if (discarded_writes || identity_slots(&self.guc).ok() != before.ok()) && self.sync_identity().is_err() {
            // The transaction has already ended, so this cannot fail it. The identity is restored
            // and `is_superuser` is off; the next statement builds a fresh env.
            self.env = None;
        }
        unwound
    }

    /// Characteristics of the block `AND CHAIN` starts after the current one, which is rolled back when
    /// `aborts`. PG saves them once the block's subtransactions are gone: an aborted one takes its
    /// read-only setting along. A statement that failed outside any savepoint has aborted the
    /// transaction itself, and with it the modes of its BEGIN and SET TRANSACTION: what it started with
    /// is left, the session defaults or the modes of the block it was chained to.
    fn chain_characteristics(&self, aborts: bool) -> Result<TxnOptions> {
        let txn = self.txn.as_ref().ok_or_else(no_txn_err)?;
        if self.block == BlockState::Failed && txn.savepoint_depth() == 0 {
            return Ok(TxnOptions { kind: TxnKind::Explicit, ..txn.initial_options() });
        }
        let read_only = if aborts { txn.is_read_only_outside_savepoints() } else { txn.is_read_only() };
        Ok(TxnOptions { read_only, ..characteristics(txn) })
    }

    /// Start a new explicit block with the given characteristics (`AND CHAIN`).
    fn start_chained(&mut self, opts: TxnOptions) -> Result<()> {
        let query_start_us = self.handle.shared().activity_timestamps().1;
        let txn = self.db.engine().begin(&self.handle, &opts)?;
        if let Some(ts) = query_start_us {
            self.handle.shared().update_activity(|a| a.xact_start_us = Some(ts));
        }
        self.guc.at_txn_start()?;
        let sample_rate = self.stmt_log_config().transaction_sample_rate;
        self.txn_sampled.set(crate::stmt_log::sample_rate(&self.log_rng, sample_rate));
        self.txn = Some(txn);
        self.block = BlockState::InBlock;
        Ok(())
    }

    /// The core transaction of the current state, for statements that need it.
    pub(crate) fn current_txn_mut(&mut self) -> Result<&mut Txn> {
        self.txn.as_mut().ok_or_else(no_txn_err)
    }

    /// Queue a WARNING for the next statement output.
    fn push_warning(&mut self, sqlstate: SqlState, message: &str) {
        self.pending_notices.push(PgError::new(sqlstate, message).with_severity(Severity::Warning));
    }

    /// BEGIN from `Started` / `ImplicitBlock` (module docs). The core transaction of an autocommit or
    /// implicit transaction is `Implicit` kind (savepoints refuse it), so when it has written nothing it
    /// is replaced by an explicit one with the same characteristics and then the modes are applied.
    /// An implicit transaction that already wrote keeps its kind (core has no way to change it).
    fn convert_to_block(&mut self, modes: &TxnModes) -> Result<()> {
        let mut current = self.txn.take().ok_or_else(no_txn_err)?;
        if current.has_written() {
            let res = apply_modes(&mut current, modes);
            self.txn = Some(current);
            res?;
        } else {
            let opts = characteristics(&current);
            // Preserve the transaction start timestamp established for the enclosing message
            // (PG: `xactStartTimestamp` stays equal to `stmtStartTimestamp` for `BEGIN; ...`).
            let saved_xact_start_us = self.handle.shared().xact_start_us();
            // Rolling back the empty implicit transaction first: `Txn::begin` sets the activity fields
            // that a rollback clears, so the new transaction must begin after it.
            let fresh = match current.rollback().and_then(|()| self.db.engine().begin(&self.handle, &opts)) {
                Ok(t) => t,
                Err(e) => {
                    // The implicit transaction is gone; ending it is what an error in an implicit block does.
                    self.block = BlockState::Idle;
                    // Re-read the catalog state: the transaction that just ended had been running.
                    let _ = self.finish_transaction(false, true);
                    return Err(e);
                }
            };
            if let Some(ts) = saved_xact_start_us {
                self.handle.shared().update_activity(|a| a.xact_start_us = Some(ts));
            }
            self.txn = Some(fresh);
            let res = match self.txn.as_mut() {
                Some(t) => apply_modes(t, modes),
                None => Err(no_txn_err()),
            };
            res?;
        }
        self.block = BlockState::InBlock;
        Ok(())
    }
}

/// The ids of the relations, sequences, types and functions in namespace `ns`, for comparing the
/// catalog of a transaction with the committed one (PG `XACT_FLAGS_ACCESSEDTEMPNAMESPACE`).
fn temp_objects(data: &pgarbor_catalog::CatalogData, ns: pgarbor_common::Oid) -> std::collections::BTreeSet<(u8, pgarbor_common::Oid)> {
    let relations = data.relations.values().filter(|r| r.namespace == ns).map(|r| (0, r.oid));
    let sequences = data.sequences.values().filter(|s| s.namespace == ns).map(|s| (1, s.oid));
    let types = data.types.values().filter(|t| t.namespace == ns).map(|t| (2, t.oid));
    let functions = data.functions.values().filter(|f| f.namespace == ns).map(|f| (3, f.oid));
    let operators = data.ext.values().filter_map(|e| match e {
        pgarbor_catalog::model::ext::ExtObject::Operator(o) if o.namespace == ns => Some((4, o.oid)),
        _ => None,
    });
    relations.chain(sequences).chain(types).chain(functions).chain(operators).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::Database;
    use crate::types::{SessionOptions, TxnStatus};
    use pgarbor_catalog::CatalogSnapshot;
    use pgarbor_sql::ir::BoundStatement;

    #[test]
    fn failed_block_error_is_25p02() {
        let e = failed_block_err();
        assert_eq!(e.sqlstate.code(), "25P02");
        assert_eq!(e.message, "current transaction is aborted, commands ignored until end of transaction block");
    }

    #[test]
    fn failed_block_accepts_only_exit_statements() {
        let commit = BoundStatement::Transaction(TransactionStmt::Commit { chain: false });
        let rb = BoundStatement::Transaction(TransactionStmt::Rollback { chain: true });
        let rb_to = BoundStatement::Transaction(TransactionStmt::RollbackToSavepoint("a".to_string()));
        let sp = BoundStatement::Transaction(TransactionStmt::Savepoint("a".to_string()));
        assert!(allowed_in_failed_block(&commit));
        assert!(allowed_in_failed_block(&rb));
        assert!(allowed_in_failed_block(&rb_to));
        assert!(!allowed_in_failed_block(&sp));
    }

    /// A statement that changes the catalog builds it once, so that creating a table among thousands
    /// does not read them all twice. A temporary table's `ON COMMIT` action still runs.
    #[test]
    fn a_committed_change_builds_the_catalog_once() -> Result<()> {
        let db = Database::in_memory()?;
        let mut s = db.session("main", SessionOptions::default())?;
        s.simple_query("CREATE TABLE warmup (id int PRIMARY KEY)")?;
        s.simple_query("SELECT 1 FROM warmup")?;
        let before = CatalogSnapshot::loads_on_this_thread();
        for i in 0..10 {
            s.simple_query(&format!("CREATE TABLE t{i} (id int PRIMARY KEY, a text)"))?;
        }
        s.simple_query("SELECT 1 FROM t9")?;
        let loads = CatalogSnapshot::loads_on_this_thread() - before;
        assert!(loads <= 11, "10 tables built the catalog {loads} times");

        s.simple_query("CREATE TEMP TABLE kept (a int) ON COMMIT DELETE ROWS")?;
        s.simple_query("INSERT INTO kept VALUES (1)")?;
        let count = s.simple_query("SELECT count(*) FROM kept")?;
        assert_eq!(format!("{:?}", count[0].result.rows()), "[[Int8(0)]]");
        Ok(())
    }

    /// pg_dump locks every table it dumps. A lock that finds the catalog unchanged does not read it again,
    /// and one that follows a change does.
    #[test]
    fn locking_a_table_does_not_read_an_unchanged_catalog() -> Result<()> {
        let db = Database::in_memory()?;
        let mut s = db.session("main", SessionOptions::default())?;
        s.simple_query("CREATE TABLE parent (a int); CREATE TABLE child () INHERITS (parent)")?;
        s.simple_query("BEGIN ISOLATION LEVEL REPEATABLE READ")?;
        s.simple_query("LOCK TABLE parent IN ACCESS SHARE MODE")?;
        let before = CatalogSnapshot::loads_on_this_thread();
        for _ in 0..10 {
            s.simple_query("LOCK TABLE parent IN ACCESS SHARE MODE")?;
        }
        assert_eq!(CatalogSnapshot::loads_on_this_thread(), before);

        let mut other = db.session("main", SessionOptions::default())?;
        other.simple_query("CREATE TABLE later () INHERITS (parent)")?;
        s.simple_query("LOCK TABLE parent IN ACCESS SHARE MODE")?;
        let held = s.simple_query("SELECT count(*) FROM pg_locks WHERE mode = 'AccessShareLock' AND relation = 'later'::regclass")?;
        assert_eq!(format!("{:?}", held[0].result.rows()), "[[Int8(1)]]");
        Ok(())
    }

    #[test]
    fn sql_isolation_maps_to_core() {
        assert_eq!(core_isolation(SqlIsolation::ReadUncommitted), IsolationLevel::ReadUncommitted);
        assert_eq!(core_isolation(SqlIsolation::ReadCommitted), IsolationLevel::ReadCommitted);
        assert_eq!(core_isolation(SqlIsolation::RepeatableRead), IsolationLevel::RepeatableRead);
        assert_eq!(core_isolation(SqlIsolation::Serializable), IsolationLevel::Serializable);
    }

    #[test]
    fn end_tags_and_bool_spelling() {
        assert_eq!(tag_for(CommitOutcome::Committed { seq: None }), "COMMIT");
        assert_eq!(tag_for(CommitOutcome::RolledBack), "ROLLBACK");
        assert_eq!(on_off(true), "on");
        assert_eq!(on_off(false), "off");
    }

    #[test]
    fn block_requirements_follow_state() {
        let db = Database::in_memory().expect("in-memory database");
        let mut s = db.session("main", SessionOptions::default()).expect("session");
        assert!(s.require_transaction_block("SAVEPOINT").is_err());
        assert!(s.prevent_in_transaction_block("VACUUM").is_ok());
        s.block = BlockState::ImplicitBlock;
        assert!(s.require_transaction_block("SAVEPOINT").is_err());
        assert!(s.require_any_block("LOCK TABLE").is_ok());
        assert_eq!(s.prevent_in_transaction_block("VACUUM").err().map(|e| e.sqlstate.code().to_string()).as_deref(), Some("25001"));
        s.block = BlockState::InBlock;
        assert!(s.require_transaction_block("SAVEPOINT").is_ok());
        s.block = BlockState::Failed;
        assert!(s.require_transaction_block("SAVEPOINT").is_ok());
        s.block = BlockState::Idle;
    }

    // Session-level behavior: needs the connect path (API-04/API-05) and simple Query (API-07/API-08).

    fn session() -> Session {
        let db = Database::in_memory().expect("in-memory database");
        db.session("main", SessionOptions::default()).expect("session")
    }

    #[test]
    fn commit_outside_block_warns_and_tags_commit() {
        let mut s = session();
        let out = s.simple_query_raw("COMMIT");
        assert!(out.error.is_none());
        assert_eq!(out.statements[0].result.tag(), "COMMIT");
        assert!(out.statements[0].notices.iter().any(|n| n.message == "there is no transaction in progress"));
        assert_eq!(out.status, TxnStatus::Idle);
    }

    #[test]
    fn savepoint_outside_block_is_25p01() {
        let mut s = session();
        let out = s.simple_query_raw("SAVEPOINT a");
        let err = out.error.expect("error");
        assert_eq!(err.sqlstate.code(), "25P01");
        assert_eq!(err.message, "SAVEPOINT can only be used in transaction blocks");
    }

    #[test]
    fn begin_twice_warns_25001() {
        let mut s = session();
        let out = s.simple_query_raw("BEGIN; BEGIN");
        assert!(out.error.is_none());
        assert_eq!(out.status, TxnStatus::InTransaction);
        assert!(out.statements[1].notices.iter().any(|n| n.message == "there is already a transaction in progress"));
    }

    #[test]
    fn error_in_block_fails_until_rollback() {
        let mut s = session();
        let out = s.simple_query_raw("BEGIN; SELECT 1/0; SELECT 1");
        assert_eq!(out.status, TxnStatus::Failed);
        let next = s.simple_query_raw("SELECT 1");
        assert_eq!(next.error.as_ref().map(|e| e.sqlstate.code()), Some("25P02"));
        let end = s.simple_query_raw("COMMIT");
        assert_eq!(end.statements[0].result.tag(), "ROLLBACK");
        assert_eq!(end.status, TxnStatus::Idle);
    }

    #[test]
    fn rollback_to_savepoint_leaves_failed_state() {
        let mut s = session();
        let out = s.simple_query_raw("BEGIN; SAVEPOINT a; SELECT 1/0");
        assert_eq!(out.status, TxnStatus::Failed);
        let back = s.simple_query_raw("ROLLBACK TO a");
        assert!(back.error.is_none());
        assert_eq!(back.status, TxnStatus::InTransaction);
    }

    #[test]
    fn on_commit_drop_retries_after_concurrent_ddl() {
        let db = Database::in_memory().expect("in-memory database");
        let mut s1 = db.session("main", SessionOptions::default()).expect("s1");
        let mut s2 = db.session("main", SessionOptions::default()).expect("s2");

        let start = s1.simple_query_raw("BEGIN; CREATE TEMP TABLE temptest(col int) ON COMMIT DROP; INSERT INTO temptest VALUES (1)");
        assert!(start.error.is_none());
        assert_eq!(start.status, TxnStatus::InTransaction);

        // Concurrent DDL on another session changes the branch catalog before s1 commits.
        let ddl = s2.simple_query_raw("CREATE TABLE other_ddl(id int)");
        assert!(ddl.error.is_none());

        let commit = s1.simple_query_raw("COMMIT");
        assert!(commit.error.is_none(), "unexpected error: {:?}", commit.error);
        assert_eq!(commit.statements[0].result.tag(), "COMMIT");
        assert!(
            !commit.statements[0].notices.iter().any(|n| n.message == "there is no transaction in progress"),
            "spurious warning on COMMIT: {:?}",
            commit.statements[0].notices
        );
        assert_eq!(commit.status, TxnStatus::Idle);

        let after = s1.simple_query_raw("SELECT * FROM temptest");
        assert_eq!(after.error.as_ref().map(|e| e.sqlstate.code()), Some("42P01"));
    }

    #[test]
    fn ensure_txn_honors_cached_default_transaction_gucs() {
        let mut s = session();
        s.simple_query("SET default_transaction_isolation = 'serializable'").unwrap();
        s.simple_query("SET default_transaction_read_only = on").unwrap();
        s.ensure_txn().unwrap();
        let txn = s.txn.as_ref().unwrap();
        assert_eq!(txn.isolation(), IsolationLevel::Serializable);
        assert!(txn.is_read_only());
        s.end_transaction(true).unwrap();

        s.simple_query("RESET default_transaction_isolation; RESET default_transaction_read_only").unwrap();
        s.ensure_txn().unwrap();
        let txn = s.txn.as_ref().unwrap();
        assert_eq!(txn.isolation(), IsolationLevel::ReadCommitted);
        assert!(!txn.is_read_only());
    }
}
