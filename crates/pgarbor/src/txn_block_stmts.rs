//! Transaction-control statement handlers and block guards on [`Session`].

use std::sync::Arc;

use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_core::{CommitOutcome, IsolationLevel, SubXactId, Txn};
use pgarbor_exec::{cursors, large_object};
use pgarbor_sql::ir::{BoundStatement, TransactionStmt, TxnModes};

use super::{
    allowed_in_failed_block, apply_modes, command, core_isolation, failed_block_err, no_txn_err,
    on_off, tag_for, temp_objects, BlockState,
};
use crate::guc::GucScope;
use crate::session::Session;
use crate::types::StatementResult;

impl Session {
    /// `BEGIN` / `START TRANSACTION` (module docs).
    fn begin_block(&mut self, modes: &TxnModes) -> Result<StatementResult> {
        match self.block {
            BlockState::InBlock | BlockState::Failed => {
                self.push_warning(SqlState::ACTIVE_SQL_TRANSACTION, "there is already a transaction in progress");
                // PG `standard_ProcessUtility` applies the modes of a nested BEGIN/START TRANSACTION
                // after the warning (errors such as 25001 after the first query still surface).
                if self.block == BlockState::InBlock
                    && let Some(t) = self.txn.as_mut() {
                        apply_modes(t, modes)?;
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
