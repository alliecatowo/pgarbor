//! Two-phase commit (PG `twophase.c`; amendment `pgarbor-core-two-phase`).
//!
//! `PREPARE TRANSACTION` stores everything a commit needs in the directory of the file and hands the
//! transaction's locks to a stand-in session. Nothing of the transaction is in a tree until `COMMIT
//! PREPARED`, which builds a transaction from the record and commits it as any other; the same storage
//! transaction removes the record. A restart therefore changes nothing but who holds the memory.
use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use pgarbor_branches::directory;
use pgarbor_common::{BranchId, Oid, PgError, RelId, Result, SqlState, TxnId};

use crate::engine::Engine;
use crate::later::StorageChange;
use crate::locks::{LockMode, LockTag};
#[cfg(test)]
use crate::rowmarks::StorageKey;
use crate::rowmarks::Marked;
use crate::sequence::{self, SequenceStore};
use crate::session::SessionShared;
use crate::ssi::PreparedReads;
use crate::txn::{GuardedWrite, Txn};
use crate::types::{IsolationLevel, SessionId, SubXactId, TxnKind, TxnOptions};
use crate::versions::TxnVersions;

#[path = "twophase_codec.rs"]
mod twophase_codec;
use twophase_codec::{corrupted, decode, encode};

/// Defensive upper bound on a single `Marked` slot span decoded from a prepared record.
/// Prevents corrupt records (e.g. `0..=u64::MAX`) from looping forever during recovery.
const MAX_MARK_SPAN: u64 = 1 << 16;

/// What `pg_prepared_xacts` shows of a prepared transaction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreparedInfo {
    pub gid: String,
    pub xid: u64,
    /// When it was prepared, microseconds since the Unix epoch.
    pub prepared_unix_us: u64,
    /// The role that prepared it.
    pub owner: Oid,
    pub database: Oid,
    pub branch: BranchId,
}

#[derive(Debug)]
struct Record {
    info: PreparedInfo,
    id: TxnId,
    generation: u64,
    isolation: IsolationLevel,
    locks: Vec<(LockTag, LockMode, SubXactId)>,
    overlay: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    range_deletes: Vec<(Vec<u8>, Vec<u8>)>,
    features: u64,
    guarded: Vec<GuardedWrite>,
    versions: TxnVersions,
    marks: Vec<Marked>,
    announced: Vec<(LockTag, SubXactId, u64, Vec<u8>)>,
    storage_changes: Vec<(SubXactId, RelId, StorageChange)>,
    /// `(table, next row id, next slot)`.
    counters: Vec<(RelId, u64, u64)>,
    next_oid: Option<Oid>,
    /// Of a SERIALIZABLE transaction.
    conflicts: PreparedReads,
}

#[derive(Debug)]
struct Held {
    record: Arc<Record>,
    session: Arc<SessionShared>,
    busy: bool,
    /// Read from the file: it was prepared before this process.
    restored: bool,
}

#[derive(Debug, Default)]
struct Inner {
    /// By identifier; `None` while `PREPARE TRANSACTION` is still storing it.
    held: BTreeMap<String, Option<Held>>,
    /// Stand-in sessions made so far.
    sessions: i32,
}

/// The prepared transactions of an engine.
#[derive(Debug, Default)]
pub(crate) struct Prepared {
    inner: Mutex<Inner>,
    has_any: std::sync::atomic::AtomicBool,
}

impl Prepared {
    #[inline]
    pub(crate) fn has_any(&self) -> bool {
        self.has_any.load(std::sync::atomic::Ordering::Acquire)
    }

    pub(crate) fn has_restored(&self) -> bool {
        if !self.has_any() {
            return false;
        }
        self.lock().held.values().flatten().any(|h| h.restored)
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn session(&self, id: SessionId) -> Option<Arc<SessionShared>> {
        if !self.has_any() {
            return None;
        }
        let inner = self.lock();
        inner.held.values().flatten().find(|h| h.session.id == id).map(|h| Arc::clone(&h.session))
    }

    fn sessions(&self) -> Vec<Arc<SessionShared>> {
        if !self.has_any() {
            return Vec::new();
        }
        self.lock().held.values().flatten().map(|h| Arc::clone(&h.session)).collect()
    }

    fn stand_in(&self, branch: BranchId, branch_name: &str, database: Oid) -> Arc<SessionShared> {
        let mut inner = self.lock();
        inner.sessions = inner.sessions.saturating_add(1);
        SessionShared::detached(SessionId(-inner.sessions), branch, branch_name, database)
    }
}

/// Keeps an identifier taken while its transaction is being stored.
struct Reservation<'e> {
    prepared: &'e Prepared,
    gid: &'e str,
    kept: bool,
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        if !self.kept {
            self.prepared.lock().held.remove(self.gid);
        }
    }
}

fn publish(session: &SessionShared, record: &Record) {
    session.update_activity(|a| {
        a.txn = Some(record.id);
        a.backend_xid = Some(TxnId(record.info.xid));
    });
    let running = crate::session::Running { txn: record.id, snapshot: None, cursors: Default::default() };
    *session.running() = Some(running);
}

impl Txn {
    /// `PREPARE TRANSACTION gid` by the role `owner`, with room for `max` prepared transactions. On
    /// success the transaction is over for its session but neither committed nor rolled back. On an error
    /// it is rolled back.
    pub fn prepare_two_phase(mut self, gid: &str, owner: Oid, max: usize) -> Result<()> {
        let engine = Arc::clone(&self.engine);
        {
            let mut inner = engine.prepared.lock();
            if inner.held.contains_key(gid) {
                let message = format!("transaction identifier \"{gid}\" is already in use");
                return Err(PgError::new(SqlState(*b"42710"), message));
            }
            if inner.held.len() >= max {
                return Err(PgError::new(SqlState(*b"53200"), "maximum number of prepared transactions reached")
                    .with_hint(format!("Increase \"max_prepared_transactions\" (currently {max}).")));
            }
            inner.held.insert(gid.to_string(), None);
        }
        let mut reservation = Reservation { prepared: &engine.prepared, gid, kept: false };
        if !self.database_ops.is_empty() {
            return Err(PgError::internal("a transaction with database operations cannot be prepared"));
        }
        let locks = engine.locks().transaction_locks(self.session.id, self.id);
        if locks.iter().any(|(tag, ..)| engine.locks().holds_for_session(self.session.id, tag)) {
            return Err(PgError::new(
                SqlState::FEATURE_NOT_SUPPORTED,
                "cannot PREPARE while holding both session-level and transaction-level locks on the same object",
            ));
        }
        // The last point at which the serializability check may still refuse the transaction.
        if engine.ssi().is_active() {
            engine.ssi().pre_commit(&self)?;
        }
        let xid = self.request_xid().0;
        let mut guarded = std::mem::take(&mut self.guarded);
        for write in &mut guarded {
            if let Some(snapshot) = &self.snapshot {
                let base = write.unchanged.iter().map(|k| snapshot.base_get(k)).collect::<Result<Vec<_>>>()?;
                write.base = Some(base);
            }
        }
        let own = &self.versions.own;
        let record = Arc::new(Record {
            info: PreparedInfo {
                gid: gid.to_string(),
                xid,
                prepared_unix_us: crate::twophase::now_us(),
                owner,
                database: self.database,
                branch: self.branch,
            },
            id: self.id,
            generation: self.generation,
            isolation: self.isolation,
            locks,
            overlay: self.overlay.committed_entries().into_iter().collect(),
            range_deletes: self.overlay.range_deletes.clone(),
            features: self.features,
            guarded,
            marks: engine.row_marks().marks_of(&|x| own.contains(&x)),
            announced: engine.announcements.of(self.id),
            storage_changes: std::mem::take(&mut self.storage_changes),
            counters: engine.ids().counters(self.branch, self.database),
            next_oid: engine.ids().next_oid_of(self.branch, self.database),
            versions: std::mem::take(&mut self.versions),
            conflicts: engine.ssi().prepared_reads(self.id),
        });
        let bytes = encode(&record)?;
        if let Err(e) = store(&engine, &self.branch, &self.branch_name, self.generation, Some(self.database), gid, Some(&bytes)) {
            // The rollback that follows discards what the transaction wrote.
            if let Ok(record) = decode(gid, &bytes) {
                self.versions = record.versions;
            }
            return Err(e);
        }
        engine.sequences().clear_session_pending(&self);
        // Durable. The stand-in takes over before this session stops running the transaction, so that no
        // snapshot sees it finished and no other transaction gets one of its locks.
        let session = engine.prepared.stand_in(self.branch, &self.branch_name, self.database);
        publish(&session, &record);
        let adopted = engine.locks().adopt_locks(Some(self.session.id), session.id, self.id, &record.locks);
        {
            let mut inner = engine.prepared.lock();
            inner.held.insert(gid.to_string(), Some(Held { record, session, busy: false, restored: false }));
            engine.prepared.has_any.store(true, std::sync::atomic::Ordering::Release);
        }
        reservation.kept = true;
        self.stats.prepare(gid);
        self.finished = true;
        self.stop_running();
        engine.storage_changes.remove_reader(self.id);
        engine.sessions().reopen(self.id);
        self.clear_activity();
        adopted
    }
}

fn now_us() -> u64 {
    pgarbor_common::time::SystemTime::now()
        .duration_since(pgarbor_common::time::UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0)
}

/// Write (`Some`) or remove the record of `gid` in one storage transaction.
/// When preparing (`record` and `database` are `Some`), also flush any pending sequence ceilings
/// for `(branch, database)` in the same write transaction so a crash before `COMMIT PREPARED`
/// cannot reissue values already handed out.
fn store(
    engine: &Engine,
    branch: &BranchId,
    name: &str,
    generation: u64,
    database: Option<Oid>,
    gid: &str,
    record: Option<&[u8]>,
) -> Result<()> {
    if engine.is_read_only() {
        return Err(PgError::new(SqlState(*b"25006"), "cannot write to a read-only database"));
    }
    // Lock order: `SequenceStore.entries` BEFORE `container.begin_write()`.
    let seq_guard = (record.is_some() && database.is_some()).then(|| engine.sequences().lock_entries());
    let pending = match (&seq_guard, database) {
        (Some(guard), Some(db)) => SequenceStore::pending_for(guard, branch, db, &[]),
        _ => Vec::new(),
    };
    let mut seq_guard = if pending.is_empty() { None } else { seq_guard };
    let mut w = engine.container().begin_write()?;
    let dir = w.directory_root();
    let written = (|| {
        let db_update = match (record, database) {
            (Some(_), Some(db)) if !pending.is_empty() => {
                let rec = directory::load_record(&w.tree(dir), branch)?
                    .filter(|r| r.is_active() && r.generation == generation)
                    .ok_or_else(|| crate::error::branch_changed_under_transaction(name))?;
                let old_root = rec
                    .database_root(db)
                    .ok_or_else(|| crate::error::database_not_in_branch(db, name))?;
                let mut batch = pgarbor_storage::WriteBatch::new();
                for &(relid, st) in &pending {
                    let key = sequence::seq_key(relid);
                    if w.get(old_root, &key)?.is_some() {
                        batch.put(&key, &st.encode()?);
                    }
                }
                if batch.is_empty() {
                    None
                } else {
                    Some((db, w.apply(old_root, &batch)?))
                }
            }
            _ => None,
        };
        let ctx = pgarbor_branches::OpCtx { commit_seq: w.commit_seq(), now_unix_ms: now_us() / 1000 };
        let mut t = w.tree(dir);
        match record {
            Some(record) => {
                // Looked up under the writer: the branch cannot be deleted or reset between this and the commit.
                let found = directory::load_record(&t, branch)?;
                if !found.is_some_and(|r| r.is_active() && r.generation == generation) {
                    return Err(crate::error::branch_changed_under_transaction(name));
                }
                if let Some((db, new_root)) = db_update {
                    pgarbor_branches::ops::advance_head(&mut t, &ctx, branch, generation, db, new_root)?;
                }
                directory::store_prepared(&mut t, gid, record)?;
                directory::store_next_xid(&mut t, engine.peek_next_txn_id())?;
                engine.store_attribute_version(&mut t)?;
            }
            None => directory::remove_prepared(&mut t, gid)?,
        }
        Ok(t.root())
    })();
    w.require_feature(pgarbor_storage::FEATURE_PREPARED_XACTS);
    match written {
        Ok(root) => w.set_directory_root(root),
        Err(e) => {
            w.abort();
            return Err(e);
        }
    }
    w.commit()?;
    if let (Some(guard), Some(db)) = (seq_guard.as_mut(), database) {
        engine.sequences().clear_pending(guard, branch, db, &pending);
    }
    Ok(())
}

impl Engine {
    /// The prepared transactions, of every branch, in identifier order.
    pub fn prepared_transactions(&self) -> Vec<PreparedInfo> {
        self.prepared.lock().held.values().flatten().map(|h| h.record.info.clone()).collect()
    }

    pub fn prepared_transaction(&self, gid: &str) -> Option<PreparedInfo> {
        let inner = self.prepared.lock();
        inner.held.get(gid).and_then(Option::as_ref).map(|h| h.record.info.clone())
    }

    /// The registered sessions and the stand-ins of prepared transactions: whoever may be running one.
    pub(crate) fn running_transactions(&self) -> HashSet<TxnId> {
        let mut running = HashSet::new();
        self.for_each_transaction_session(|s| {
            if let Some(txn) = s.current_txn() {
                running.insert(txn);
            }
        });
        running
    }

    /// Visit every registered session and every prepared-transaction stand-in without allocating
    /// or sorting a `Vec<Arc<SessionShared>>`.
    pub(crate) fn for_each_transaction_session(&self, mut f: impl FnMut(&SessionShared)) {
        // Stand-ins first: a transaction being prepared is in one of the two lists at any time.
        if self.prepared.has_any() {
            let inner = self.prepared.lock();
            for held in inner.held.values().flatten() {
                f(&held.session);
            }
        }
        let sessions = self.sessions().sessions.read().unwrap_or_else(|e| e.into_inner());
        for session in sessions.values() {
            f(session);
        }
    }

    pub(crate) fn transaction_sessions(&self) -> Vec<Arc<SessionShared>> {
        // Stand-ins first: a transaction being prepared is in one of the two lists at any time.
        let mut all = self.prepared.sessions();
        all.extend(self.sessions().all());
        all
    }

    /// `COMMIT PREPARED` (`commit`) or `ROLLBACK PREPARED`. The caller checks who may do it. A failed
    /// attempt leaves the transaction prepared (unless `ROLLBACK PREPARED` already removed its
    /// durable record from disk).
    pub fn finish_prepared(self: &Arc<Self>, gid: &str, commit: bool) -> Result<()> {
        struct BusyGuard<'a> { prepared: &'a Prepared, gid: &'a str, removed: bool }
        impl Drop for BusyGuard<'_> {
            fn drop(&mut self) {
                if !self.removed && let Some(Some(held)) = self.prepared.lock().held.get_mut(self.gid) { held.busy = false; }
            }
        }
        let (record, session) = {
            let mut inner = self.prepared.lock();
            let Some(Some(held)) = inner.held.get_mut(gid) else {
                return Err(PgError::new(SqlState::UNDEFINED_OBJECT, format!("prepared transaction with identifier \"{gid}\" does not exist")));
            };
            if held.busy {
                return Err(PgError::new(SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE, format!("prepared transaction with identifier \"{gid}\" is busy")));
            }
            held.busy = true;
            (Arc::clone(&held.record), Arc::clone(&held.session))
        };
        let mut busy_guard = BusyGuard { prepared: &self.prepared, gid, removed: false };
        let mut removed_on_disk = false;
        let done = self.resolve(&record, &session, commit, &mut removed_on_disk);
        if done.is_ok() || removed_on_disk {
            if !commit || done.is_ok() { self.record_resolved_logical(record.info.xid, &done); }
            let mut inner = self.prepared.lock();
            inner.held.remove(gid);
            self.prepared.has_any.store(inner.held.values().any(Option::is_some), std::sync::atomic::Ordering::Release);
            busy_guard.removed = true;
        }
        done.map(|_| ())
    }

    pub(crate) fn record_resolved_logical(&self, xid: u64, done: &Result<crate::types::CommitOutcome>) {
        // `Committed` was already registered inside `txn.commit()`; discard on rollback or error.
        if !matches!(done, Ok(crate::types::CommitOutcome::Committed { .. })) { self.discard_logical_txn(xid); }
    }

    fn resolve(
        self: &Arc<Self>, record: &Record, session: &Arc<SessionShared>, commit: bool, removed_on_disk: &mut bool,
    ) -> Result<crate::types::CommitOutcome> {
        let gid = &record.info.gid;
        if !commit { store(self, &record.info.branch, "", record.generation, None, gid, None)?; *removed_on_disk = true; }
        let opts = TxnOptions { kind: TxnKind::Explicit, isolation: record.isolation, ..Default::default() };
        // The record is decoded anew: a commit changes what it is given, and may have to be tried again.
        let fresh = decode(gid, &encode(record)?)?;
        let mut txn = Txn::prepare(Arc::clone(self), Arc::clone(session), &opts)?;
        txn.id = fresh.id;
        txn.xid = Some(TxnId(fresh.info.xid));
        txn.generation = fresh.generation;
        txn.read_only = false;
        txn.wrote = true;
        txn.prepared_gid = Some(gid.clone());
        txn.features |= fresh.features;
        for (start, end) in &fresh.range_deletes {
            txn.overlay.delete_range(start, end)?;
        }
        for (key, value) in &fresh.overlay {
            match value {
                Some(value) => txn.overlay.put(key, value)?,
                None => txn.overlay.delete(key)?,
            }
        }
        txn.guarded = fresh.guarded;
        txn.versions = fresh.versions;
        txn.storage_changes = fresh.storage_changes;
        txn.announced_keys = fresh.announced.into_iter().map(|(tag, ..)| tag).collect();
        // The statement that decides is what commits, whichever way it decides.
        txn.stats.count_as_commit();
        let stats = pgarbor_common::relstats::TxnStats::new(Arc::clone(&self.stats), (record.info.branch, record.info.database));
        let outcome = if commit {
            match txn.commit() {
                Ok(o) => o,
                Err(e) => {
                    if directory::prepared_records(&self.container().snapshot().directory()).is_ok_and(|rs| rs.iter().all(|(k, _)| k != gid)) { *removed_on_disk = true; }
                    return Err(e);
                }
            }
        } else { txn.rollback()?; crate::types::CommitOutcome::RolledBack };
        stats.resolve_prepared(gid, commit);
        Ok(outcome)
    }

    /// Take up the transactions that were prepared when the file was last open.
    pub(crate) fn restore_prepared(&self) -> Result<()> {
        let stored = directory::prepared_records(&self.container().snapshot().directory())?;
        for (gid, bytes) in stored {
            let record = Arc::new(decode(&gid, &bytes)?);
            let (branch, database) = (record.info.branch, record.info.database);
            let head = self.branch_head(&branch, database)?;
            let session = self.prepared.stand_in(branch, &head.record.name, database);
            publish(&session, &record);
            if record.isolation == IsolationLevel::Serializable {
                let state = decode(&gid, &bytes)?.conflicts;
                self.ssi().restore(record.id, (branch, database), self.container().commit_seq().0, state);
            }
            self.locks().adopt_locks(None, session.id, record.id, &record.locks)?;
            for (tag, subxact, item, value) in &record.announced {
                self.announcements.add(tag.clone(), record.id, *subxact, *item, value.clone());
            }
            let own = |x: u64| record.versions.own.contains(&x);
            for mark in &record.marks {
                if mark.first > mark.last || (mark.last - mark.first) >= MAX_MARK_SPAN {
                    return Err(corrupted());
                }
                for slot in mark.first..=mark.last {
                    match mark.ended {
                        Some(cid) => {
                            self.row_marks().end_version(mark.key, slot, 0, mark.xid, cid, mark.mode);
                        }
                        None => self.row_marks().lock_version(mark.key, slot, 0, mark.xid, &own, mark.mode),
                    }
                }
            }
            for &(relid, rowid, slot) in &record.counters {
                self.ids().reserve_counters(&head.tree, (branch, database, relid), rowid, slot)?;
            }
            if let Some(next) = record.next_oid {
                self.ids().reserve_oid(branch, database, next);
            }
            for new in record.versions.storages.values() {
                self.ids().reserve_storage_id(new.id);
            }
            let ids = record.versions.own.iter().copied().chain([record.id.0, record.info.xid]);
            let next = ids.max().unwrap_or(0).saturating_add(1);
            self.next_txn.fetch_max(next, std::sync::atomic::Ordering::SeqCst);
            let held = Held { record, session, busy: false, restored: true };
            let mut inner = self.prepared.lock();
            inner.held.insert(gid, Some(held));
            self.prepared.has_any.store(true, std::sync::atomic::Ordering::Release);
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "twophase_tests.rs"]
mod tests;
