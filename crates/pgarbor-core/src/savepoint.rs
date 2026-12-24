//! SAVEPOINT / RELEASE SAVEPOINT / ROLLBACK TO SAVEPOINT (TXN-06, PG xact.c DefineSavepoint,
//! ReleaseSavepoint, RollbackToSavepoint). Lease CORE-05.
//!
//! Semantics (PostgreSQL 18, oracle-verified where marked):
//! - All three require an explicit block: `TxnKind::Implicit` →
//!   `error::outside_transaction_block("SAVEPOINT" | "RELEASE SAVEPOINT" | "ROLLBACK TO SAVEPOINT")`
//!   (25P01, oracle).
//! - SAVEPOINT and RELEASE in a Failed transaction → 25P02 (oracle: RELEASE after an error gives
//!   `current transaction is aborted...`). ROLLBACK TO is allowed in Failed state.
//! - Names may repeat; lookups use the INNERMOST savepoint with that name. Unknown name →
//!   `error::savepoint_does_not_exist(name)` (3B001, oracle).
//! - SAVEPOINT: push `Savepoint{name, mark: overlay.mark(), subxact: SubXactId(++last_subxact)}`
//!   after `overlay.set_logging(true)` (so the mark is meaningful).
//! - RELEASE `s`: pops `s` and every savepoint above it; their locks are reassigned to the
//!   enclosing subxact (`locks.reassign_subxacts(session, txn, s.subxact, parent_subxact)`, and
//!   `held_keys` entries with subxact >= s.subxact get the parent's id); if no savepoints remain,
//!   `overlay.set_logging(false)`. Overlay contents are kept.
//! - ROLLBACK TO `s`: `overlay.rollback_to(s.mark)`; release locks taken since
//!   (`locks.release_subxacts(session, txn, s.subxact)` and drop matching `held_keys`; oracle:
//!   another session can then update the row without blocking); pop savepoints ABOVE `s` but KEEP
//!   `s` itself, re-arming it with a NEW subxact id (`++last_subxact`) and the same mark; state
//!   Failed → InProgress. The snapshot is unchanged (RR keeps its snapshot; RC refreshes next
//!   statement anyway). Sequence advances are not undone (their overlay writes are unlogged).
use crate::overlay::OverlayMark;
use crate::txn::Txn;
use crate::types::SubXactId;
use crate::error;
use crate::later::StorageChange;
use crate::types::{TxnKind, TxnState};
use crate::versions::Storages;
use pgarbor_common::{RelId, Result};
use std::collections::HashMap;
use std::ops::Bound;

/// Name of the savepoint entries of internal subtransactions (cannot be written in SQL).
const INTERNAL_SUBXACT: &str = "\u{0}internal subtransaction";

// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Savepoint {
    pub name: String,
    pub mark: OverlayMark,
    pub subxact: SubXactId,
    /// Tables this transaction gave a new storage before the savepoint ([`crate::versions`]).
    pub(crate) storages: Storages,
    /// The enclosing level's read-only setting, which holds again once this one ends (PG `prevXactReadOnly`).
    pub(crate) read_only: bool,
    /// [`Txn::require_feature`] bits at the savepoint.
    pub(crate) features: u64,
    /// [`Txn::writes_so_far`] at the savepoint.
    pub(crate) writes: u64,
}

/// Tables whose storage this transaction made, with the subtransaction that did (PG `rd_createSubid`
/// and `rd_newRelfilelocatorSubid`). A committed subtransaction passes its tables on to its parent.
#[derive(Debug, Default)]
pub(crate) struct NewStorage {
    created: HashMap<RelId, SubXactId>,
    replaced: HashMap<RelId, SubXactId>,
}

impl NewStorage {
    fn release(&mut self, from: SubXactId, parent: SubXactId) {
        for subxact in self.created.values_mut().chain(self.replaced.values_mut()) {
            if *subxact >= from {
                *subxact = parent;
            }
        }
    }

    fn rollback(&mut self, from: SubXactId) {
        self.created.retain(|_, subxact| *subxact < from);
        self.replaced.retain(|_, subxact| *subxact < from);
    }
}

impl Txn {
    /// The transaction writes data that only builds knowing `bits` can read. The file requires them from
    /// its commit on; rolling back the write takes the requirement with it.
    pub fn require_feature(&mut self, bits: u64) {
        self.features |= bits;
    }

    /// The current subtransaction created `table`, or (`created` = false) gave it new, empty storage.
    pub fn note_new_storage(&mut self, table: RelId, created: bool) {
        let subxact = self.current_subxact();
        let tables = if created { &mut self.new_storage.created } else { &mut self.new_storage.replaced };
        tables.insert(table, subxact);
    }

    /// An index of `table` is being built from newer rows than the transaction's snapshot shows, so it
    /// may not lead to all of those (PG `indcheckxmin`).
    pub fn note_indexed_later(&mut self, table: RelId) {
        self.indexed_later.insert(table);
    }

    pub fn indexed_later(&self) -> impl Iterator<Item = RelId> + '_ {
        self.indexed_later.iter().copied()
    }

    /// The transaction dropped a temporary relation: no catalog shows any more that it used one. A rollback
    /// to a savepoint does not undo that, as PG's `XACT_FLAGS_ACCESSEDTEMPNAMESPACE` stays.
    pub fn note_temp_drop(&mut self) {
        self.dropped_temp = true;
    }

    /// Whether [`Txn::note_temp_drop`] was called.
    pub fn has_dropped_temp(&self) -> bool {
        self.dropped_temp
    }

    /// Call before a change of `relation` that older snapshots see as any other: if this transaction froze
    /// its contents, they are what those snapshots go on to read.
    pub fn keep_frozen_contents(&mut self, relation: RelId) -> Result<()> {
        let last = self.storage_changes.iter().rev().find(|c| c.1 == relation);
        if !matches!(last, Some((_, _, StorageChange::Frozen))) {
            return Ok(());
        }
        let mut entries = std::collections::BTreeMap::new();
        for (low, high) in crate::later::relation_ranges(relation) {
            let range = (Bound::Included(low.as_slice()), Bound::Excluded(high.as_slice()));
            entries.extend(self.scan_latest(range.0, range.1, usize::MAX)?);
        }
        self.note_storage_change(relation, StorageChange::Kept(std::sync::Arc::new(entries)));
        Ok(())
    }

    /// What the relation holds for older snapshots changes when the current subtransaction commits.
    pub fn note_storage_change(&mut self, relation: RelId, change: StorageChange) {
        self.storage_changes.push((self.current_subxact(), relation, change));
    }

    /// Whether [`Txn::note_new_storage`] holds for the current subtransaction or a committed child.
    pub fn has_new_storage(&self, table: RelId) -> bool {
        let subxact = Some(self.current_subxact());
        let NewStorage { created, replaced } = &self.new_storage;
        created.get(&table).copied() == subxact || replaced.get(&table).copied() == subxact
    }

    /// `SAVEPOINT name`.
    pub fn savepoint(&mut self, name: &str) -> Result<()> {
        if self.kind == TxnKind::Implicit {
            return Err(error::outside_transaction_block("SAVEPOINT"));
        }
        self.check_not_failed()?;
        // Logging must be on before the mark is taken so the mark is meaningful.
        self.overlay.set_logging(true)?;
        self.last_subxact += 1;
        let sp = Savepoint { name: name.to_string(), mark: self.overlay.mark(), subxact: SubXactId(self.last_subxact), storages: self.versions.storages(), read_only: self.read_only, features: self.features, writes: self.overlay.writes };
        self.savepoints.push(sp);
        Ok(())
    }

    /// `RELEASE [SAVEPOINT] name`.
    pub fn release_savepoint(&mut self, name: &str) -> Result<()> {
        if self.kind == TxnKind::Implicit {
            return Err(error::outside_transaction_block("RELEASE SAVEPOINT"));
        }
        self.check_not_failed()?;
        let idx = self
            .savepoints
            .iter()
            .rposition(|s| s.name == name)
            .ok_or_else(|| error::savepoint_does_not_exist(name))?;
        let from = self.savepoints[idx].subxact;
        let parent = if idx > 0 { self.savepoints[idx - 1].subxact } else { SubXactId::TOP };
        self.engine.locks().reassign_subxacts(self.session.id, self.id, from, parent)?;
        self.new_storage.release(from, parent);
        self.stats.release_subxacts(from.0, parent.0);
        self.storage_changes.iter_mut().filter(|c| c.0 >= from).for_each(|c| c.0 = parent);
        for h in self.held_keys.values_mut() {
            if h.subxact >= from {
                h.subxact = parent;
            }
        }
        self.read_only = self.savepoints[idx].read_only;
        self.savepoints.truncate(idx);
        if self.savepoints.is_empty() {
            self.overlay.set_logging(false)?;
        }
        Ok(())
    }

    /// `ROLLBACK TO [SAVEPOINT] name`.
    pub fn rollback_to_savepoint(&mut self, name: &str) -> Result<()> {
        if self.kind == TxnKind::Implicit {
            return Err(error::outside_transaction_block("ROLLBACK TO SAVEPOINT"));
        }
        let idx = self
            .savepoints
            .iter()
            .rposition(|s| s.name == name)
            .ok_or_else(|| error::savepoint_does_not_exist(name))?;
        let mark = self.savepoints[idx].mark;
        let from = self.savepoints[idx].subxact;
        self.overlay.rollback_to(mark)?;
        self.features = self.savepoints[idx].features;
        let storages = self.savepoints[idx].storages.clone();
        self.rollback_versions(from, storages);
        self.engine.locks().release_subxacts(self.session.id, self.id, from)?;
        self.held_keys.retain(|_, h| h.subxact < from);
        self.forget_announced(from);
        self.new_storage.rollback(from);
        self.stats.rollback_subxacts(from.0);
        self.storage_changes.retain(|c| c.0 < from);
        self.read_only = self.savepoints[idx].read_only;
        // Pop everything above the target; keep the target, re-armed with a fresh subxact id.
        self.savepoints.truncate(idx + 1);
        self.last_subxact += 1;
        self.savepoints[idx].subxact = SubXactId(self.last_subxact);
        if self.state == TxnState::Failed {
            self.state = TxnState::InProgress;
        }
        Ok(())
    }

    /// The read-only setting of the transaction itself, whatever its open savepoints changed.
    pub fn is_read_only_outside_savepoints(&self) -> bool {
        self.savepoints.first().map_or(self.read_only, |s| s.read_only)
    }

    /// Number of active savepoints.
    pub fn savepoint_depth(&self) -> usize {
        self.savepoints.len()
    }

    /// Start an INTERNAL subtransaction (PL/pgSQL `BEGIN ... EXCEPTION` blocks, PG
    /// `BeginInternalSubTransaction`). Unlike `SAVEPOINT` it is legal in implicit transactions.
    /// Returns a token for [`Txn::release_subxact`] / [`Txn::rollback_subxact`] (amendment core-04).
    pub fn begin_subxact(&mut self) -> Result<usize> {
        self.check_not_failed()?;
        self.overlay.set_logging(true)?;
        self.last_subxact += 1;
        let sp = Savepoint { name: INTERNAL_SUBXACT.to_string(), mark: self.overlay.mark(), subxact: SubXactId(self.last_subxact), storages: self.versions.storages(), read_only: self.read_only, features: self.features, writes: self.overlay.writes };
        self.savepoints.push(sp);
        Ok(self.savepoints.len())
    }

    /// Commit an internal subtransaction: its writes and locks move to the enclosing level.
    pub fn release_subxact(&mut self, token: usize) -> Result<()> {
        let idx = self.internal_subxact_index(token)?;
        let from = self.savepoints[idx].subxact;
        let parent = if idx > 0 { self.savepoints[idx - 1].subxact } else { SubXactId::TOP };
        self.engine.locks().reassign_subxacts(self.session.id, self.id, from, parent)?;
        self.new_storage.release(from, parent);
        self.stats.release_subxacts(from.0, parent.0);
        self.storage_changes.iter_mut().filter(|c| c.0 >= from).for_each(|c| c.0 = parent);
        for h in self.held_keys.values_mut() {
            if h.subxact >= from {
                h.subxact = parent;
            }
        }
        self.read_only = self.savepoints[idx].read_only;
        self.savepoints.truncate(idx);
        if self.savepoints.is_empty() {
            self.overlay.set_logging(false)?;
        }
        Ok(())
    }

    /// Abort an internal subtransaction: undo its writes, release its locks, and leave the
    /// transaction in progress (PG `RollbackAndReleaseCurrentSubTransaction`).
    pub fn rollback_subxact(&mut self, token: usize) -> Result<()> {
        let idx = self.internal_subxact_index(token)?;
        let mark = self.savepoints[idx].mark;
        let from = self.savepoints[idx].subxact;
        self.overlay.rollback_to(mark)?;
        // What is undone here does not keep the statement that began the subtransaction from restarting.
        if self.savepoints[idx].writes == self.restart_point {
            self.restart_point = self.overlay.writes;
        }
        self.features = self.savepoints[idx].features;
        let storages = self.savepoints[idx].storages.clone();
        self.rollback_versions(from, storages);
        self.engine.locks().release_subxacts(self.session.id, self.id, from)?;
        self.held_keys.retain(|_, h| h.subxact < from);
        self.forget_announced(from);
        self.new_storage.rollback(from);
        self.stats.rollback_subxacts(from.0);
        self.storage_changes.retain(|c| c.0 < from);
        self.read_only = self.savepoints[idx].read_only;
        self.savepoints.truncate(idx);
        if self.savepoints.is_empty() {
            self.overlay.set_logging(false)?;
        }
        if self.state == TxnState::Failed {
            self.state = TxnState::InProgress;
        }
        Ok(())
    }

    fn internal_subxact_index(&self, token: usize) -> Result<usize> {
        match token.checked_sub(1) {
            Some(idx) if self.savepoints.get(idx).is_some_and(|s| s.name == INTERNAL_SUBXACT) => Ok(idx),
            _ => Err(error::internal("internal subtransaction is not the expected savepoint level")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::Engine;
    use crate::locks::mode::LockMode;
    use crate::options::{EngineOptions, SessionRequest};
    use crate::types::{TxnOptions, WaitPolicy};
        use pgarbor_storage::MemVfs;
    use std::sync::Arc;

    fn engine() -> Arc<Engine> {
        let opts = EngineOptions { vfs: Some(Arc::new(MemVfs::new())), ..EngineOptions::default() };
        Engine::create("sp-test.pga".as_ref(), &opts).unwrap()
    }

    fn session(e: &Arc<Engine>) -> crate::session::SessionHandle {
        e.attach_session(&SessionRequest::embedded("main"))
        .unwrap()
    }

    fn explicit() -> TxnOptions {
        TxnOptions { kind: TxnKind::Explicit, ..TxnOptions::default() }
    }

    #[test]
    fn implicit_requires_block() {
        let e = engine();
        let s = session(&e);
        let mut t = e.begin(&s, &TxnOptions::default()).unwrap();
        let err = t.savepoint("s1").unwrap_err();
        assert_eq!(err.message, "SAVEPOINT can only be used in transaction blocks");
        assert!(t.release_savepoint("s1").is_err());
        assert!(t.rollback_to_savepoint("s1").is_err());
    }

    #[test]
    fn rollback_to_undoes_overlay() {
        let e = engine();
        let s = session(&e);
        let mut t = e.begin(&s, &explicit()).unwrap();
        t.overlay.put(b"a", b"1").unwrap();
        t.savepoint("s1").unwrap();
        t.overlay.put(b"b", b"2").unwrap();
        t.rollback_to_savepoint("s1").unwrap();
        assert!(t.overlay.get(b"a").is_some());
        assert!(t.overlay.get(b"b").is_none());
        // Twice works and the savepoint survives.
        t.overlay.put(b"c", b"3").unwrap();
        t.rollback_to_savepoint("s1").unwrap();
        assert!(t.overlay.get(b"c").is_none());
        assert_eq!(t.savepoint_depth(), 1);
    }

    #[test]
    fn duplicate_names_use_innermost() {
        let e = engine();
        let s = session(&e);
        let mut t = e.begin(&s, &explicit()).unwrap();
        t.savepoint("x").unwrap();
        t.overlay.put(b"a", b"1").unwrap();
        t.savepoint("x").unwrap();
        t.overlay.put(b"b", b"2").unwrap();
        t.rollback_to_savepoint("x").unwrap();
        assert!(t.overlay.get(b"a").is_some());
        assert!(t.overlay.get(b"b").is_none());
        assert_eq!(t.savepoint_depth(), 2);
        t.release_savepoint("x").unwrap();
        assert_eq!(t.savepoint_depth(), 1);
        t.release_savepoint("x").unwrap();
        assert_eq!(t.savepoint_depth(), 0);
        assert!(t.overlay.get(b"a").is_some());
    }

    #[test]
    fn unknown_name_is_3b001() {
        let e = engine();
        let s = session(&e);
        let mut t = e.begin(&s, &explicit()).unwrap();
        let err = t.release_savepoint("nope").unwrap_err();
        assert_eq!(err.message, "savepoint \"nope\" does not exist");
        assert!(t.rollback_to_savepoint("nope").is_err());
    }

    #[test]
    fn failed_state_rules() {
        let e = engine();
        let s = session(&e);
        let mut t = e.begin(&s, &explicit()).unwrap();
        t.savepoint("s1").unwrap();
        t.mark_failed();
        assert!(t.release_savepoint("s1").is_err());
        assert!(t.savepoint("s2").is_err());
        t.rollback_to_savepoint("s1").unwrap();
        assert_eq!(t.state(), TxnState::InProgress);
    }

    #[test]
    fn locks_released_on_rollback_to() {
        let e = engine();
        let s1 = session(&e);
        let s2 = session(&e);
        let mut t1 = e.begin(&s1, &explicit()).unwrap();
        let mut t2 = e.begin(&s2, &explicit()).unwrap();
        t1.savepoint("s1").unwrap();
        t1.lock_key(b"k", LockMode::ForUpdate, WaitPolicy::Block).unwrap();
        assert!(t1.held_keys.contains_key(b"k".as_slice()));
        t1.rollback_to_savepoint("s1").unwrap();
        assert!(t1.held_keys.is_empty());
        let out = t2.lock_key(b"k", LockMode::ForUpdate, WaitPolicy::NoWait);
        assert!(out.is_ok());
    }
}
