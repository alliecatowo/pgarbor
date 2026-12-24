//! Undo of a statement that is given up and run again (amendment pgarbor-restart-01).
//!
//! A mark is taken before a statement writes. Giving the attempt up undoes what it wrote and keeps every
//! lock. It takes no subtransaction id, so the rows the statement writes are stamped as they would be without.
//!
//! What PostgreSQL does not undo with a transaction stays done. Sequence calls are remembered in the order
//! they were made, and the next attempt is handed their results instead of making them again. Session
//! advisory locks are counted by the lock manager (`locks::balance`).

use std::any::Any;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use pgarbor_common::relstats::ChangeMark;
use pgarbor_common::{Oid, RelId, Result, TxnId};

use crate::overlay::OverlayMark;
use crate::savepoint::NewStorage;
use crate::txn::Txn;
use crate::locks::mode::LockMode;
use crate::locks::table::LockScope;
use crate::locks::tag::LockTag;
use crate::types::SubXactId;
use crate::versions::VersionsMark;

/// A call that moved a sequence, with its result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SequenceCall {
    Next(i64),
    Set { value: i64, is_called: bool },
}

/// The calls on one sequence. The first `done` are those of the attempts that stand so far; the rest were
/// made by abandoned attempts and are still to be asked for again.
#[derive(Debug, Default)]
pub(crate) struct SequenceCalls {
    calls: Vec<SequenceCall>,
    done: usize,
}

#[derive(Debug, Default)]
pub(crate) struct Attempts {
    /// Marks that are neither kept nor abandoned. The undo log stays while there is one.
    pub(crate) open: u32,
    sequences: HashMap<Oid, SequenceCalls>,
    /// Sequences whose state an open attempt wrote (CREATE and ALTER SEQUENCE, RESTART). Abandoning it
    /// discards that state with what was drawn from it, so those calls are made anew.
    rewritten: HashSet<Oid>,
    /// The catalog the statement was bound against (opaque to core).
    basis: Option<Basis>,
    /// See [`Txn::output_left`].
    pub(crate) output_left: bool,
    /// Table locks of schema changes taken under an open attempt, one entry for each grant.
    schema_locks: Vec<(RelId, LockMode, SubXactId)>,
    /// Where in `schema_locks` each open attempt starts.
    starts: Vec<usize>,
    /// Where the attempt that runs an abandoned one again starts: the abandoned one kept its locks.
    restart_from: Option<usize>,
    /// How often the running statement gave its table locks back.
    yields: u32,
}

/// A statement that has given its table locks back this often waits with them: a catalog lock that is
/// always taken again would otherwise keep it from ever running.
const MAX_YIELDS: u32 = 10;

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
    /// `done` of each sequence.
    sequences: Vec<(Oid, usize)>,
    /// The sequences the attempts around this one had written.
    rewritten: HashSet<Oid>,
    advisory: usize,
    stats: ChangeMark,
    catalog_written_in: Option<u64>,
    indexed_later: BTreeSet<RelId>,
    dropped_temp: bool,
    temp_writes: bool,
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
        let start = self.attempts.restart_from.take().unwrap_or(self.attempts.schema_locks.len());
        self.attempts.starts.push(start);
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
            sequences: self.attempts.sequences.iter().map(|(relid, s)| (*relid, s.done)).collect(),
            rewritten: self.attempts.rewritten.clone(),
            advisory: self.engine.locks().advisory_mark(self.session.id),
            stats: self.stats.mark_changes(),
            catalog_written_in: self.catalog_written_in,
            indexed_later: self.indexed_later.clone(),
            dropped_temp: self.dropped_temp,
            temp_writes: self.temp_writes,
        })
    }

    /// The attempt stands. A mark of a transaction that has ended meanwhile does nothing.
    pub fn keep_attempt(&mut self, mark: AttemptMark) -> Result<()> {
        if mark.txn != self.id {
            return Ok(());
        }
        self.attempts.open = self.attempts.open.saturating_sub(1);
        self.attempts.starts.pop();
        self.attempts.restart_from = None;
        if self.attempts.open == 0 {
            self.attempts.schema_locks.clear();
            self.attempts.yields = 0;
            self.attempts.rewritten.clear();
            for sequence in self.attempts.sequences.values_mut() {
                sequence.calls.drain(..sequence.done);
                sequence.done = 0;
            }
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
            self.attempts.schema_locks.iter_mut().filter(|l| l.2 >= opened).for_each(|l| l.2 = parent);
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
        self.stats.restore_changes(mark.stats);
        self.catalog_written_in = mark.catalog_written_in;
        self.indexed_later = mark.indexed_later;
        self.dropped_temp = mark.dropped_temp;
        self.temp_writes = mark.temp_writes;
        for (relid, sequence) in &mut self.attempts.sequences {
            sequence.done = mark.sequences.iter().find(|(of, _)| of == relid).map_or(0, |(_, done)| *done);
        }
        self.attempts.rewritten = mark.rewritten;
        self.engine.locks().advisory_rewind(self.session.id, mark.advisory);
        self.attempts.open = self.attempts.open.saturating_sub(1);
        self.attempts.restart_from = self.attempts.starts.pop();
        if !mark.was_logging && self.savepoints.is_empty() {
            self.overlay.set_logging(false)?;
        }
        Ok(())
    }

    /// A schema change took a table lock. A statement that can be run again may give it back
    /// ([`Txn::yield_schema_locks`]).
    pub fn note_schema_lock(&mut self, relid: RelId, mode: LockMode) {
        if self.attempts.open > 0 {
            let subxact = self.current_subxact();
            self.attempts.schema_locks.push((relid, mode, subxact));
        }
    }

    /// Whether the innermost attempt has table locks of a schema change that it may give back: nothing
    /// has left the statement, and it has not done this too often.
    pub fn can_yield_schema_locks(&self) -> bool {
        let attempts = &self.attempts;
        !attempts.output_left
            && attempts.yields < MAX_YIELDS
            && attempts.starts.last().is_some_and(|&from| from < attempts.schema_locks.len())
    }

    /// Give back the table locks of the innermost attempt, which the caller then abandons: before it
    /// waits for something whose holder may want one of those tables. Locks held before stay.
    pub fn yield_schema_locks(&mut self) -> Result<()> {
        let Some(&from) = self.attempts.starts.last() else { return Ok(()) };
        self.attempts.yields += 1;
        for (relid, mode, subxact) in self.attempts.schema_locks.split_off(from.min(self.attempts.schema_locks.len())) {
            let tag = LockTag::Relation { branch: self.branch, database: self.database, relid };
            let scope = LockScope::Transaction { txn: self.id, subxact };
            self.engine.locks().release_one(self.session.id, scope, &tag, mode)?;
        }
        Ok(())
    }

    /// Whether the next call on `relid` an abandoned attempt made is `wanted`: the caller then takes its
    /// result instead of making it again. Any other call takes another path from here on, so the rest of
    /// what was remembered is dropped.
    pub(crate) fn repeat_sequence_call(&mut self, relid: Oid, wanted: impl Fn(SequenceCall) -> bool) -> Option<SequenceCall> {
        let sequence = self.attempts.sequences.get_mut(&relid)?;
        match sequence.calls.get(sequence.done) {
            Some(&call) if wanted(call) => {
                sequence.done += 1;
                Some(call)
            }
            _ => {
                sequence.calls.truncate(sequence.done);
                None
            }
        }
    }

    pub(crate) fn note_sequence_rewritten(&mut self, relid: Oid) {
        if self.attempts.open > 0 {
            self.attempts.rewritten.insert(relid);
        }
    }

    /// Whether an open attempt wrote the state of `relid`.
    pub(crate) fn sequence_rewritten(&self, relid: Oid) -> bool {
        self.attempts.rewritten.contains(&relid)
    }

    pub(crate) fn record_sequence_call(&mut self, relid: Oid, call: SequenceCall) {
        if self.attempts.open > 0 {
            let sequence = self.attempts.sequences.entry(relid).or_default();
            sequence.calls.push(call);
            sequence.done = sequence.calls.len();
        }
    }

    /// The statement ended: nothing is run again.
    pub fn forget_attempts(&mut self) {
        self.attempts.sequences.clear();
        self.attempts.rewritten.clear();
        self.attempts.basis = None;
        self.attempts.output_left = false;
    }

    pub fn set_statement_basis(&mut self, basis: Option<Basis>) {
        self.attempts.basis = basis;
    }

    pub fn statement_basis(&self) -> Option<Basis> {
        self.attempts.basis.clone()
    }
}
