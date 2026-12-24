//! Undo of a statement that is given up and run again (amendment pgarbor-restart-01).
//!
//! A mark is taken before a statement writes. Giving the attempt up undoes what it wrote and keeps every
//! lock. It takes no subtransaction id, so the rows the statement writes are stamped as they would be without.
//!
//! What PostgreSQL does not undo with a transaction (`nextval`, session advisory locks) stays done. The next
//! attempt is handed the recorded results instead of doing it again.

use std::any::Any;
use std::sync::Arc;

use pgarbor_common::{Oid, Result, TxnId};

use crate::locks::advisory::{AdvisoryKey, AdvisoryMode, UnlockResult};
use crate::overlay::OverlayMark;
use crate::savepoint::NewStorage;
use crate::txn::Txn;
use crate::types::SubXactId;
use crate::versions::VersionsMark;

/// Something an attempt did that undoing it leaves in place.
#[derive(Clone, Debug)]
pub enum Effect {
    NextValue { relid: Oid, value: i64 },
    AdvisoryLocked { key: AdvisoryKey, mode: AdvisoryMode },
    AdvisoryUnlocked { key: AdvisoryKey, mode: AdvisoryMode, result: UnlockResult },
}

#[derive(Debug, Default)]
pub(crate) struct Attempts {
    /// Marks that are neither kept nor abandoned. The undo log stays while there is one.
    pub(crate) open: u32,
    /// Effects of the open attempts.
    made: Vec<Effect>,
    /// Effects of abandoned attempts that the next one has not asked for yet.
    replay: Vec<Effect>,
    /// The catalog the statement was bound against (opaque to core).
    basis: Option<Basis>,
}

/// The catalog a statement was bound against, as the layer above knows it.
#[derive(Clone)]
pub struct Basis(pub Arc<dyn Any + Send + Sync>);

impl std::fmt::Debug for Basis {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Basis")
    }
}

/// Where a transaction stood when a statement began.
#[must_use = "a mark is kept or abandoned"]
pub struct AttemptMark {
    txn: TxnId,
    /// `None`: nothing was written yet, so undoing is forgetting every write.
    overlay: Option<OverlayMark>,
    was_logging: bool,
    savepoints: usize,
    versions: VersionsMark,
    new_storage: NewStorage,
    storage_changes: usize,
    guarded: usize,
    database_ops: usize,
    features: u64,
    read_only: bool,
    wrote: bool,
    made: usize,
}

impl Txn {
    pub fn mark_attempt(&mut self) -> Result<AttemptMark> {
        let was_logging = self.overlay.is_logging();
        let overlay = if !was_logging && self.overlay.is_empty() {
            None
        } else {
            self.overlay.set_logging(true)?;
            Some(self.overlay.mark())
        };
        self.attempts.open += 1;
        Ok(AttemptMark {
            txn: self.id,
            overlay,
            was_logging,
            savepoints: self.savepoints.len(),
            versions: self.versions_mark(),
            new_storage: self.new_storage.clone(),
            storage_changes: self.storage_changes.len(),
            guarded: self.guarded.len(),
            database_ops: self.database_ops.len(),
            features: self.features,
            read_only: self.read_only,
            wrote: self.wrote,
            made: self.attempts.made.len(),
        })
    }

    /// The attempt stands. A mark of a transaction that has ended meanwhile does nothing.
    pub fn keep_attempt(&mut self, mark: AttemptMark) -> Result<()> {
        if mark.txn != self.id {
            return Ok(());
        }
        self.attempts.open = self.attempts.open.saturating_sub(1);
        if self.attempts.open == 0 {
            self.attempts.made.clear();
        }
        if !mark.was_logging && self.savepoints.is_empty() {
            self.overlay.set_logging(false)?;
        }
        Ok(())
    }

    /// Undo what was written since the mark. Locks, row locks among them, stay until the transaction ends.
    pub fn abandon_attempt(&mut self, mark: AttemptMark) -> Result<()> {
        if mark.txn != self.id {
            return Ok(());
        }
        // Levels the attempt left open: their locks belong to the level it started in.
        if let Some(opened) = self.savepoints.get(mark.savepoints).map(|s| s.subxact) {
            let parent = self.savepoints[..mark.savepoints].last().map_or(SubXactId::TOP, |s| s.subxact);
            self.engine.locks().reassign_subxacts(self.session.id, self.id, opened, parent)?;
            self.held_keys.values_mut().filter(|h| h.subxact >= opened).for_each(|h| h.subxact = parent);
            self.savepoints.truncate(mark.savepoints);
        }
        match mark.overlay {
            Some(at) => self.overlay.rollback_to(at)?,
            None => self.overlay.forget_all(),
        }
        self.restore_versions(mark.versions);
        self.new_storage = mark.new_storage;
        self.storage_changes.truncate(mark.storage_changes);
        self.guarded.truncate(mark.guarded);
        self.database_ops.truncate(mark.database_ops);
        self.features = mark.features;
        self.read_only = mark.read_only;
        self.wrote = mark.wrote;
        let undone = self.attempts.made.split_off(mark.made.min(self.attempts.made.len()));
        self.attempts.replay.extend(undone);
        self.attempts.open = self.attempts.open.saturating_sub(1);
        if !mark.was_logging && self.savepoints.is_empty() {
            self.overlay.set_logging(false)?;
        }
        Ok(())
    }

    /// Note an effect of the statement that is running.
    pub fn record_effect(&mut self, effect: Effect) {
        if self.attempts.open > 0 {
            self.attempts.made.push(effect);
        }
    }

    /// The effect an abandoned attempt already had that `wanted` picks: the caller takes its result
    /// instead of doing it again.
    pub fn replay_effect(&mut self, wanted: impl Fn(&Effect) -> bool) -> Option<Effect> {
        let at = self.attempts.replay.iter().position(wanted)?;
        let effect = self.attempts.replay.remove(at);
        self.record_effect(effect.clone());
        Some(effect)
    }

    /// Effects of abandoned attempts that no longer describe what a later call would return.
    pub fn forget_replay(&mut self, stale: impl Fn(&Effect) -> bool) {
        self.attempts.replay.retain(|e| !stale(e));
    }

    pub fn set_statement_basis(&mut self, basis: Option<Basis>) {
        self.attempts.basis = basis;
    }

    pub fn statement_basis(&self) -> Option<Basis> {
        self.attempts.basis.clone()
    }
}
