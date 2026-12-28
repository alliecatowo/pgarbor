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
//! `SET LOCAL` warns (25P01) only in state `Started`. `SAVEPOINT` uses `require_transaction_block`, `LOCK` `require_any_block`,
//! `VACUUM`/`DISCARD ALL`/`CREATE DATABASE` use `prevent_in_transaction_block`.
//! Statements other than ROLLBACK / ROLLBACK TO / COMMIT / END / ABORT in `Failed` fail with 25P02 BEFORE
//! they are bound (`check_statement_allowed`).
use std::sync::Arc;
use pgarbor_exec::{cursors, large_object};
use pgarbor_common::{PgError, Result, Severity, SqlState};
use pgarbor_core::{CommitOutcome, IsolationLevel, SubXactId, Txn, TxnKind, TxnOptions};
use pgarbor_exec::after;
use pgarbor_catalog::persist::keys;
use pgarbor_catalog::model::ObjKind;
use pgarbor_common::KvRead;
use pgarbor_exec::error::is_catalog_retry;
use pgarbor_sql::ir::{BoundStatement, IsolationLevel as SqlIsolation, TransactionStmt, TxnModes};

use crate::guc::{GucScope, GucTable};
use crate::run_stmt::MAX_CATALOG_ATTEMPTS;
use crate::session::Session;
use crate::session_utility::identity_slots;
use crate::types::StatementResult;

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
    /// statement. An error ends the connection.
    #[allow(dead_code)]
    pub(crate) fn run_login_triggers(&mut self) -> Result<()> {
        let (_, snapshot) = crate::bootstrap::read_catalog_in(&self.db, &self.branch_name(), self.database_oid)?;
        self.run_login_triggers_in(&snapshot)
    }

    /// [`Self::run_login_triggers`] reusing an already-fetched catalog snapshot.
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
        self.portals.clear();
        // The next transaction compares against its own committed catalog; until it reads one, the
        // cached env must not treat labels this transaction added as uncommitted.
        self.env = self.env.take().map(|env| env.with_committed(None));
        let pid = self.pid();
        large_object::end_transaction(pid);
        cursors::end_transaction(self.session_key());
        self.db.end_replayed_transaction(pid, committed);
        {
            let mut listen = self.listen.borrow_mut();
            if committed {
                self.db.inner.engine.stats().server().notify_queued(listen.notify_lengths());
                listen.at_commit(self.db.notify_hub(), pid);
            } else {
                listen.at_abort();
            }
        }
        self.revert_identity_with(!committed && wrote, |guc| guc.at_txn_end(committed))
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

    /// `BEGIN` / `START TRANSACTION` (module docs).
    fn begin_block(&mut self, modes: &TxnModes) -> Result<StatementResult> {
        match self.block {
            BlockState::InBlock | BlockState::Failed => {
                self.push_warning(SqlState::ACTIVE_SQL_TRANSACTION, "there is already a transaction in progress");
                // PG `standard_ProcessUtility` applies the modes of a nested BEGIN/START TRANSACTION
                // after the warning (errors such as 25001 after the first query still surface).
                if self.block == BlockState::InBlock {
                    if let Some(t) = self.txn.as_mut() {
                        apply_modes(t, modes)?;
                    }
                }
            }
            _ => self.convert_to_block(modes)?,
        }
        Ok(command("BEGIN"))
    }

    /// `COMMIT [AND CHAIN]` / `END` (module docs).
    fn commit_statement(&mut self, chain: bool) -> Result<StatementResult> {
        match self.block {
            BlockState::InBlock | BlockState::Failed => {
                let kept = self.chain_characteristics(self.block == BlockState::Failed)?;
                let outcome = self.end_transaction(true)?;
                self.mid_statement_commit = true;
                if chain {
                    self.start_chained(kept)?;
                }
                Ok(command(tag_for(outcome)))
            }
            _ => {
                if chain {
                    return Err(PgError::new(
                        SqlState::NO_ACTIVE_SQL_TRANSACTION,
                        "COMMIT AND CHAIN can only be used in transaction blocks",
                    ));
                }
                self.push_warning(SqlState::NO_ACTIVE_SQL_TRANSACTION, "there is no transaction in progress");
                let outcome = self.end_transaction(true)?;
                self.mid_statement_commit = true;
                Ok(command(tag_for(outcome)))
            }
        }
    }

    /// `PREPARE TRANSACTION` (PG `PrepareTransactionBlock`, `PrepareTransaction`). Outside a block, or in a
    /// failed one, it rolls back. A transaction that cannot be prepared is rolled back too.
    fn prepare_transaction(&mut self, gid: &str) -> Result<StatementResult> {
        if matches!(self.block, BlockState::Started | BlockState::ImplicitBlock) {
            self.push_warning(SqlState::NO_ACTIVE_SQL_TRANSACTION, "there is no transaction in progress");
        }
        if matches!(self.block, BlockState::Started | BlockState::Failed) {
            self.end_transaction(false)?;
            return Ok(command("ROLLBACK"));
        }
        if let Err(refused) = self.check_preparable(gid) {
            self.end_transaction(false)?;
            return Err(refused);
        }
        let max = self.db.inner.opts.max_prepared_transactions;
        let owner = self.user_oid;
        let txn = self.txn.take().ok_or_else(no_txn_err)?;
        let wrote = txn.has_written();
        self.block = BlockState::Idle;
        self.deferred = Default::default();
        let stored = txn.prepare_two_phase(gid, owner, max);
        // For the session it ends like a commit: its settings stay.
        let cleanup = self.finish_transaction(stored.is_ok(), wrote);
        // The catalog this session has in mind is the prepared one, which is not committed.
        self.env = None;
        stored?;
        cleanup?;
        Ok(command("PREPARE TRANSACTION"))
    }

    /// Whether the open transaction can be prepared, checked in the order of PG `PrepareTransaction`.
    fn check_preparable(&mut self, gid: &str) -> Result<()> {
        let refuse = |why: &str| {
            Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, format!("cannot PREPARE a transaction that has {why}")))
        };
        self.run_deferred()?;
        if cursors::has_new_holdable(self.session_key()) {
            return refuse("created a cursor WITH HOLD");
        }
        self.run_on_commit()?;
        if self.used_temp_relations()? {
            return refuse("operated on temporary objects");
        }
        if self.txn.as_ref().is_some_and(Txn::has_exported_snapshots) {
            return refuse("exported snapshots");
        }
        // PG `GIDSIZE`, with the terminating zero.
        if gid.len() >= 200 {
            let message = format!("transaction identifier \"{gid}\" is too long");
            return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, message));
        }
        if self.db.inner.opts.max_prepared_transactions == 0 {
            return Err(PgError::new(SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE, "prepared transactions are disabled")
                .with_hint("Set \"max_prepared_transactions\" to a nonzero value."));
        }
        if self.listen.borrow().blocks_prepare() {
            return refuse("executed LISTEN, UNLISTEN, or NOTIFY");
        }
        Ok(())
    }

    /// Whether the open transaction created a temporary relation or holds a lock on one (PG
    /// `XACT_FLAGS_ACCESSEDTEMPNAMESPACE`).
    fn used_temp_relations(&mut self) -> Result<bool> {
        if self.txn.as_ref().is_some_and(|t| t.has_dropped_temp()) {
            return Ok(true);
        }
        let session = self.handle.id();
        let env = self.refresh_env()?;
        let Some(temp) = env.existing_temp_namespace() else { return Ok(false) };
        let locks = self.db.engine().locks().snapshot()?;
        let locked = |oid| locks.iter().any(|l| l.session == session && l.granted && l.tag.relation == Some(oid));
        let created = |oid| env.committed().is_some_and(|c| c.relation(oid).is_none());
        let used = env.snapshot().user_relations().any(|r| r.namespace == temp && (created(r.oid) || locked(r.oid)));
        // PG marks the transaction when it creates or drops any object in the temporary namespace
        // (functions, types, sequences, views, ...), not only relations.
        let changed = env.committed().is_some_and(|c| (c.namespace(temp).is_none() && env.snapshot().namespace(temp).is_some()) || temp_objects(c.data(), temp) != temp_objects(env.snapshot().data(), temp));
        Ok(used || changed)
    }

    /// `COMMIT PREPARED` / `ROLLBACK PREPARED`: no transaction is ever prepared.
    fn finish_prepared(&mut self, what: &'static str, gid: &str) -> Result<StatementResult> {
        self.prevent_in_transaction_block(what)?;
        let engine = Arc::clone(self.db.engine());
        let Some(prepared) = engine.prepared_transaction(gid) else {
            let message = format!("prepared transaction with identifier \"{gid}\" does not exist");
            return Err(PgError::new(SqlState::UNDEFINED_OBJECT, message));
        };
        if prepared.owner != self.user_oid && self.guc.show("is_superuser")? != "on" {
            return Err(PgError::new(SqlState::INSUFFICIENT_PRIVILEGE, "permission denied to finish prepared transaction")
                .with_hint("Must be superuser or the user that prepared the transaction."));
        }
        let elsewhere = |what: &str| {
            PgError::new(SqlState::FEATURE_NOT_SUPPORTED, format!("prepared transaction belongs to another {what}"))
                .with_hint(format!("Connect to the {what} where the transaction was prepared to finish it."))
        };
        if prepared.branch != self.handle.shared().branch {
            return Err(elsewhere("branch"));
        }
        if prepared.database != self.database_oid {
            return Err(elsewhere("database"));
        }
        let commit = what == "COMMIT PREPARED";
        engine.finish_prepared(gid, commit)?;
        Ok(command(what))
    }

    /// `ROLLBACK [AND CHAIN]` / `ABORT` (module docs).
    fn rollback_statement(&mut self, chain: bool) -> Result<StatementResult> {
        match self.block {
            BlockState::InBlock | BlockState::Failed => {
                let kept = self.chain_characteristics(true)?;
                self.end_transaction(false)?;
                self.mid_statement_commit = true;
                if chain {
                    self.start_chained(kept)?;
                }
                Ok(command("ROLLBACK"))
            }
            _ => {
                if chain {
                    return Err(PgError::new(
                        SqlState::NO_ACTIVE_SQL_TRANSACTION,
                        "ROLLBACK AND CHAIN can only be used in transaction blocks",
                    ));
                }
                self.push_warning(SqlState::NO_ACTIVE_SQL_TRANSACTION, "there is no transaction in progress");
                self.end_transaction(false)?;
                self.mid_statement_commit = true;
                Ok(command("ROLLBACK"))
            }
        }
    }

    /// `SAVEPOINT name` (module docs).
    fn savepoint_statement(&mut self, name: &str) -> Result<StatementResult> {
        self.require_transaction_block("SAVEPOINT")?;
        self.current_txn_mut()?.savepoint(name)?;
        self.guc.at_savepoint(name)?;
        self.deferred.savepoint(name);
        self.portals.begin_savepoint(name);
        large_object::savepoint(self.pid(), name);
        self.listen.borrow_mut().begin_level(Some(name));
        cursors::begin_level(self.session_key(), Some(name));
        Ok(command("SAVEPOINT"))
    }

    /// `RELEASE [SAVEPOINT] name` (module docs).
    fn release_statement(&mut self, name: &str) -> Result<StatementResult> {
        self.require_transaction_block("RELEASE SAVEPOINT")?;
        self.current_txn_mut()?.release_savepoint(name)?;
        self.portals.end_savepoint(name, false);
        self.deferred.release_savepoint(name);
        large_object::release(self.pid(), name);
        self.listen.borrow_mut().release_level(Some(name));
        cursors::end_savepoint(self.session_key(), name, false);
        self.guc.at_release(name)?;
        Ok(command("RELEASE"))
    }

    /// `ROLLBACK TO [SAVEPOINT] name` (module docs). A failed block becomes `InBlock` again.
    fn rollback_to_statement(&mut self, name: &str) -> Result<StatementResult> {
        self.require_transaction_block("ROLLBACK TO SAVEPOINT")?;
        let wrote = self.current_txn_mut()?.has_written();
        self.current_txn_mut()?.rollback_to_savepoint(name)?;
        self.portals.end_savepoint(name, true);
        self.deferred.rollback_to_savepoint(name);
        large_object::rollback_to(self.pid(), name);
        self.listen.borrow_mut().rollback_level(Some(name));
        cursors::end_savepoint(self.session_key(), name, true);
        self.block = BlockState::InBlock;
        self.revert_identity_with(wrote, |guc| guc.at_rollback_to(name))?;
        Ok(command("ROLLBACK"))
    }

    /// `SET TRANSACTION modes` (module docs).
    fn set_transaction_statement(&mut self, modes: &TxnModes) -> Result<StatementResult> {
        self.warn_no_transaction_block("SET TRANSACTION");
        apply_modes(self.current_txn_mut()?, modes)?;
        Ok(command("SET"))
    }

    /// `SET TRANSACTION SNAPSHOT` (PG `ImportSnapshot`).
    fn import_snapshot(&mut self, id: &str) -> Result<StatementResult> {
        self.warn_no_transaction_block("SET TRANSACTION");
        let txn = self.current_txn_mut()?;
        if txn.snapshot().is_some() || txn.xid().is_some() || txn.current_subxact() != SubXactId::TOP {
            return Err(PgError::new(
                SqlState::ACTIVE_SQL_TRANSACTION,
                "SET TRANSACTION SNAPSHOT must be called before any query",
            ));
        }
        if !matches!(txn.isolation(), IsolationLevel::RepeatableRead | IsolationLevel::Serializable) {
            return Err(PgError::new(
                SqlState::FEATURE_NOT_SUPPORTED,
                "a snapshot-importing transaction must have isolation level SERIALIZABLE or REPEATABLE READ",
            ));
        }
        if !id.chars().all(|c| matches!(c, '0'..='9' | 'A'..='F' | '-')) {
            return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("invalid snapshot identifier: \"{id}\"")));
        }
        txn.import_snapshot(id)?;
        // What the session cached is the catalog as of now.
        self.env = None;
        Ok(command("SET"))
    }

    /// `SET SESSION CHARACTERISTICS AS TRANSACTION modes` (module docs).
    fn set_session_characteristics(&mut self, modes: &TxnModes) -> Result<StatementResult> {
        if let Some(level) = modes.isolation {
            let value = core_isolation(level).as_pg_str().to_string();
            self.guc.set("default_transaction_isolation", &[value], GucScope::Session)?;
        }
        if let Some(read_only) = modes.read_only {
            self.guc.set("default_transaction_read_only", &[on_off(read_only)], GucScope::Session)?;
        }
        if let Some(deferrable) = modes.deferrable {
            self.guc.set("default_transaction_deferrable", &[on_off(deferrable)], GucScope::Session)?;
        }
        Ok(command("SET"))
    }

    /// `Started` -> `ImplicitBlock`; other states unchanged.
    pub(crate) fn begin_implicit_block(&mut self) {
        if self.block == BlockState::Started {
            self.block = BlockState::ImplicitBlock;
        }
    }

    /// `ImplicitBlock` -> `Started`; other states unchanged.
    pub(crate) fn end_implicit_block(&mut self) {
        if self.block == BlockState::ImplicitBlock {
            self.block = BlockState::Started;
        }
    }

    /// End of a top-level command: commit if `Started` (module docs).
    pub(crate) fn finish_command(&mut self) -> Result<Option<CommitOutcome>> {
        if self.block != BlockState::Started {
            return Ok(None);
        }
        self.end_transaction(true).map(Some)
    }

    /// Error cleanup per state (module docs).
    pub(crate) fn abort_after_error(&mut self, err: &PgError) -> Result<()> {
        // The error's text and SQLSTATE do not change the transition; only the block state does.
        let _ = err;
        match self.block {
            BlockState::Idle => {
                // No transaction to end: discard portals and pending LISTEN/NOTIFY work only.
                self.portals.clear();
                self.listen.borrow_mut().at_abort();
                Ok(())
            }
            BlockState::Started | BlockState::ImplicitBlock => self.end_transaction(false).map(|_| ()),
            BlockState::InBlock => {
                let txn = self.current_txn_mut()?;
                txn.mark_failed();
                let wrote = txn.has_written();
                self.block = BlockState::Failed;
                // PG aborts the (sub)transaction at once, which sets its parameters back: the client
                // hears of it with the error, and `client_encoding` applies again from here.
                self.revert_identity_with(wrote, |guc| guc.at_statement_error())
            }
            BlockState::Failed => Ok(()),
        }
    }

    /// 25P02 check for a statement about to be bound while the block is `Failed` (`stmt` is `None` when
    /// the kind is not known yet: then only transaction-control keywords of the raw text are
    /// recognized: the caller binds transaction statements with the cached env first).
    pub(crate) fn check_statement_allowed(&self, stmt: &BoundStatement) -> Result<()> {
        if self.block == BlockState::Failed && !allowed_in_failed_block(stmt) {
            return Err(failed_block_err());
        }
        Ok(())
    }

    /// Execute a transaction-control statement (module docs).
    pub(crate) fn exec_transaction_stmt(&mut self, t: &TransactionStmt) -> Result<StatementResult> {
        // A statement outside any transaction runs in a transaction of its own (xact.c
        // StartTransactionCommand); the other states already have one.
        self.ensure_txn()?;
        if self.block == BlockState::Failed {
            let accepted = matches!(
                t,
                TransactionStmt::Begin(_)
                    | TransactionStmt::Commit { .. }
                    | TransactionStmt::Rollback { .. }
                    | TransactionStmt::RollbackToSavepoint(_)
                    | TransactionStmt::PrepareTransaction(_)
            );
            if !accepted {
                return Err(failed_block_err());
            }
        }
        match t {
            TransactionStmt::Begin(modes) => self.begin_block(modes),
            TransactionStmt::Commit { chain } => self.commit_statement(*chain),
            TransactionStmt::Rollback { chain } => self.rollback_statement(*chain),
            TransactionStmt::Savepoint(name) => self.savepoint_statement(name),
            TransactionStmt::ReleaseSavepoint(name) => self.release_statement(name),
            TransactionStmt::RollbackToSavepoint(name) => self.rollback_to_statement(name),
            TransactionStmt::SetTransaction(modes) => self.set_transaction_statement(modes),
            TransactionStmt::ImportSnapshot(id) => self.import_snapshot(id),
            TransactionStmt::PrepareTransaction(gid) => self.prepare_transaction(gid),
            TransactionStmt::CommitPrepared(gid) => self.finish_prepared("COMMIT PREPARED", gid),
            TransactionStmt::RollbackPrepared(gid) => self.finish_prepared("ROLLBACK PREPARED", gid),
            TransactionStmt::SetSessionCharacteristics(modes) => self.set_session_characteristics(modes),
        }
    }

    /// 25P01 `{what} can only be used in transaction blocks` unless the state is `InBlock`/`Failed`
    /// (PG `RequireTransactionBlock`: LOCK TABLE, SAVEPOINT, DECLARE, ...). `ImplicitBlock` counts as NOT
    /// a block here (oracle: `lock table t; select 1` in one Query string fails).
    pub(crate) fn require_transaction_block(&self, what: &str) -> Result<()> {
        match self.block {
            BlockState::InBlock | BlockState::Failed => Ok(()),
            _ => Err(PgError::new(
                SqlState::NO_ACTIVE_SQL_TRANSACTION,
                format!("{what} can only be used in transaction blocks"),
            )),
        }
    }

    /// [`Session::require_transaction_block`] for LOCK TABLE and DECLARE CURSOR, which several statements in one
    /// Query string may also use; the savepoint commands may not.
    pub(crate) fn require_any_block(&self, what: &str) -> Result<()> {
        match self.block {
            BlockState::ImplicitBlock => Ok(()),
            _ => self.require_transaction_block(what),
        }
    }

    /// WARNING 25P01 `{what} can only be used in transaction blocks` for a statement whose effect ends
    /// with the transaction of its own it runs in (PG `WarnNoTransactionBlock`).
    pub(crate) fn warn_no_transaction_block(&mut self, what: &str) {
        if self.block == BlockState::Started {
            self.push_warning(
                SqlState::NO_ACTIVE_SQL_TRANSACTION,
                &format!("{what} can only be used in transaction blocks"),
            );
        }
    }

    /// 25001 `{what} cannot run inside a transaction block` when the state is `ImplicitBlock`, `InBlock`
    /// or `Failed` (PG `PreventInTransactionBlock`: VACUUM, DISCARD ALL, CREATE/DROP DATABASE, CREATE
    /// INDEX CONCURRENTLY...). Oracle: `select 1; discard all` and `select 1; vacuum` fail; a single
    /// statement (`Started`) passes.
    pub(crate) fn prevent_in_transaction_block(&self, what: &str) -> Result<()> {
        match self.block {
            BlockState::ImplicitBlock | BlockState::InBlock | BlockState::Failed => Err(PgError::new(
                SqlState::ACTIVE_SQL_TRANSACTION,
                format!("{what} cannot run inside a transaction block"),
            )),
            _ => Ok(()),
        }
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
