//! Two-phase commit (PG `twophase.c`; amendment `pgarbor-core-two-phase`).
//!
//! `PREPARE TRANSACTION` stores everything a commit needs in the directory of the file and hands the
//! transaction's locks to a stand-in session. Nothing of the transaction is in a tree until `COMMIT
//! PREPARED`, which builds a transaction from the record and commits it as any other; the same storage
//! transaction removes the record. A restart therefore changes nothing but who holds the memory.
use std::ops::Bound;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use pgarbor_branches::directory;
use pgarbor_common::{BranchId, Oid, PgError, RelId, Result, SqlState, TxnId};

use crate::engine::Engine;
use crate::later::StorageChange;
use crate::locks::{LockMode, LockTag};
use crate::rowmarks::{EndedRun, Marked, StorageKey};
use crate::sequence::{self, SequenceStore};
use crate::session::SessionShared;
use crate::ssi::{KeyRange, PreparedReads};
use crate::txn::{GuardedWrite, Txn};
use crate::types::{IsolationLevel, SessionId, SubXactId, TxnKind, TxnOptions};
use crate::versions::{NewStorage, TxnVersions};

const FORMAT_V1: u8 = 1;
const FORMAT: u8 = 2;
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
        struct BusyGuard<'a> {
            prepared: &'a Prepared,
            gid: &'a str,
            removed: bool,
        }
        impl Drop for BusyGuard<'_> {
            fn drop(&mut self) {
                if !self.removed {
                    let mut inner = self.prepared.lock();
                    if let Some(Some(held)) = inner.held.get_mut(self.gid) {
                        held.busy = false;
                    }
                }
            }
        }

        let (record, session) = {
            let mut inner = self.prepared.lock();
            let Some(Some(held)) = inner.held.get_mut(gid) else {
                let message = format!("prepared transaction with identifier \"{gid}\" does not exist");
                return Err(PgError::new(SqlState::UNDEFINED_OBJECT, message));
            };
            if held.busy {
                let message = format!("prepared transaction with identifier \"{gid}\" is busy");
                return Err(PgError::new(SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE, message));
            }
            held.busy = true;
            (Arc::clone(&held.record), Arc::clone(&held.session))
        };
        let mut busy_guard = BusyGuard { prepared: &self.prepared, gid, removed: false };
        let mut removed_on_disk = false;
        let done = self.resolve(&record, &session, commit, &mut removed_on_disk);
        if done.is_ok() || removed_on_disk {
            match &done {
                Ok(seq) if commit => self.record_logical_committed(record.info.xid, seq.unwrap_or_else(|| self.container.commit_seq())),
                _ => self.discard_logical_txn(record.info.xid),
            }
            let mut inner = self.prepared.lock();
            inner.held.remove(gid);
            self.prepared.has_any.store(inner.held.values().any(Option::is_some), std::sync::atomic::Ordering::Release);
            busy_guard.removed = true;
        }
        done.map(|_| ())
    }

    fn resolve(
        self: &Arc<Self>,
        record: &Record,
        session: &Arc<SessionShared>,
        commit: bool,
        removed_on_disk: &mut bool,
    ) -> Result<Option<pgarbor_common::CommitSeq>> {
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
        let seq = if commit {
            match txn.commit()? {
                crate::types::CommitOutcome::Committed { seq } => seq,
                crate::types::CommitOutcome::RolledBack => None,
            }
        } else {
            txn.rollback()?;
            None
        };
        stats.resolve_prepared(gid, commit);
        Ok(seq)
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

// The record, little-endian, in field order. It starts with the format byte, the branch and the database
// (`pgarbor_branches::directory::require_no_prepared` reads the branch).

struct Out(Vec<u8>);

impl Out {
    fn u8(&mut self, v: u8) {
        self.0.push(v);
    }
    fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn len(&mut self, v: usize) -> Result<()> {
        let v = u32::try_from(v).map_err(|_| {
            PgError::new(SqlState::PROGRAM_LIMIT_EXCEEDED, "two-phase state file maximum length exceeded")
        })?;
        self.u32(v);
        Ok(())
    }
    fn bytes(&mut self, v: &[u8]) -> Result<()> {
        self.len(v.len())?;
        self.0.extend_from_slice(v);
        Ok(())
    }
    fn optional(&mut self, v: Option<&[u8]>) -> Result<()> {
        self.u8(u8::from(v.is_some()));
        v.map_or(Ok(()), |v| self.bytes(v))
    }
    fn bound(&mut self, bound: &Bound<Vec<u8>>) -> Result<()> {
        match bound {
            Bound::Unbounded => self.u8(0),
            Bound::Included(key) => {
                self.u8(1);
                self.bytes(key)?;
            }
            Bound::Excluded(key) => {
                self.u8(2);
                self.bytes(key)?;
            }
        }
        Ok(())
    }
    fn tag(&mut self, tag: &LockTag) -> Result<()> {
        match tag {
            LockTag::Relation { branch, database, relid } => {
                self.u8(0);
                self.0.extend_from_slice(&branch.0);
                self.u32(*database);
                self.u32(*relid);
            }
            LockTag::Key { branch, database, key } => {
                self.u8(1);
                self.0.extend_from_slice(&branch.0);
                self.u32(*database);
                self.bytes(key)?;
            }
            LockTag::Advisory { branch, database, key1, key2, field4 } => {
                self.u8(2);
                self.0.extend_from_slice(&branch.0);
                self.u32(*database);
                self.u32(*key1);
                self.u32(*key2);
                self.u32(u32::from(*field4));
            }
            LockTag::Object { branch, database, classid, objid, objsubid } => {
                self.u8(3);
                self.0.extend_from_slice(&branch.0);
                self.u32(*database);
                self.u32(*classid);
                self.u32(*objid);
                self.u32(*objsubid as u32);
            }
            LockTag::VirtualTransaction { .. } | LockTag::SpeculativeToken { .. } => {
                return Err(PgError::internal("a transaction's own lock cannot be stored"));
            }
        }
        Ok(())
    }
    fn mode(&mut self, mode: LockMode) {
        let at = MODES.iter().position(|m| *m == mode).unwrap_or(0);
        self.u8(at as u8);
    }
    fn storage_key(&mut self, key: &StorageKey) {
        self.0.extend_from_slice(&key.branch.0);
        self.u32(key.database);
        self.u32(key.relid);
        self.u64(key.storage);
    }
    fn runs(&mut self, runs: &[EndedRun]) -> Result<()> {
        self.len(runs.len())?;
        for run in runs {
            self.u64(run.xid);
            self.storage_key(&run.key);
            self.u64(run.first);
            self.u64(run.last);
        }
        Ok(())
    }
}

const MODES: [LockMode; 12] = [
    LockMode::AccessShare,
    LockMode::RowShare,
    LockMode::RowExclusive,
    LockMode::ShareUpdateExclusive,
    LockMode::Share,
    LockMode::ShareRowExclusive,
    LockMode::Exclusive,
    LockMode::AccessExclusive,
    LockMode::ForKeyShare,
    LockMode::ForShare,
    LockMode::ForNoKeyUpdate,
    LockMode::ForUpdate,
];

fn corrupted() -> PgError {
    PgError::corruption("corrupted record of a prepared transaction")
}

struct In<'a>(&'a [u8]);

impl<'a> In<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let (head, rest) = self.0.split_at_checked(n).ok_or_else(corrupted)?;
        self.0 = rest;
        Ok(head)
    }
    fn u8(&mut self) -> Result<u8> {
        Ok(*self.take(1)?.first().ok_or_else(corrupted)?)
    }
    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().map_err(|_| corrupted())?))
    }
    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().map_err(|_| corrupted())?))
    }
    fn many<T>(&mut self, mut one: impl FnMut(&mut Self) -> Result<T>) -> Result<Vec<T>> {
        let n = self.u32()?;
        let mut out = Vec::new();
        for _ in 0..n {
            out.push(one(self)?);
        }
        Ok(out)
    }
    fn bytes(&mut self) -> Result<Vec<u8>> {
        let n = self.u32()? as usize;
        Ok(self.take(n)?.to_vec())
    }
    fn bound(&mut self) -> Result<Bound<Vec<u8>>> {
        match self.u8()? {
            0 => Ok(Bound::Unbounded),
            1 => Ok(Bound::Included(self.bytes()?)),
            2 => Ok(Bound::Excluded(self.bytes()?)),
            _ => Err(corrupted()),
        }
    }
    fn optional(&mut self) -> Result<Option<Vec<u8>>> {
        match self.u8()? {
            0 => Ok(None),
            _ => self.bytes().map(Some),
        }
    }
    fn branch(&mut self) -> Result<BranchId> {
        Ok(BranchId(self.take(16)?.try_into().map_err(|_| corrupted())?))
    }
    fn tag(&mut self) -> Result<LockTag> {
        let kind = self.u8()?;
        let (branch, database) = (self.branch()?, self.u32()?);
        Ok(match kind {
            0 => LockTag::Relation { branch, database, relid: self.u32()? },
            1 => LockTag::Key { branch, database, key: self.bytes()? },
            2 => {
                let (key1, key2) = (self.u32()?, self.u32()?);
                let field4 = u16::try_from(self.u32()?).map_err(|_| corrupted())?;
                LockTag::Advisory { branch, database, key1, key2, field4 }
            }
            3 => {
                let (classid, objid) = (self.u32()?, self.u32()?);
                LockTag::Object { branch, database, classid, objid, objsubid: self.u32()? as i32 }
            }
            _ => return Err(corrupted()),
        })
    }
    fn mode(&mut self) -> Result<LockMode> {
        MODES.get(usize::from(self.u8()?)).copied().ok_or_else(corrupted)
    }
    fn storage_key(&mut self) -> Result<StorageKey> {
        Ok(StorageKey { branch: self.branch()?, database: self.u32()?, relid: self.u32()?, storage: self.u64()? })
    }
    fn runs(&mut self) -> Result<Vec<EndedRun>> {
        self.many(|r| Ok(EndedRun { xid: r.u64()?, key: r.storage_key()?, first: r.u64()?, last: r.u64()? }))
    }
}

fn isolation_code(level: IsolationLevel) -> u8 {
    match level {
        IsolationLevel::ReadUncommitted => 0,
        IsolationLevel::ReadCommitted => 1,
        IsolationLevel::RepeatableRead => 2,
        IsolationLevel::Serializable => 3,
    }
}

fn encode(r: &Record) -> Result<Vec<u8>> {
    let mut o = Out(vec![FORMAT]);
    o.0.extend_from_slice(&r.info.branch.0);
    o.u32(r.info.database);
    o.u32(r.info.owner);
    o.u64(r.info.xid);
    o.u64(r.info.prepared_unix_us);
    o.u64(r.id.0);
    o.u64(r.generation);
    o.u8(isolation_code(r.isolation));
    o.len(r.locks.len())?;
    for (tag, mode, subxact) in &r.locks {
        o.tag(tag)?;
        o.mode(*mode);
        o.u32(subxact.0);
    }
    o.len(r.overlay.len())?;
    for (key, value) in &r.overlay {
        o.bytes(key)?;
        o.optional(value.as_deref())?;
    }
    o.len(r.guarded.len())?;
    for write in &r.guarded {
        o.bytes(&write.key)?;
        o.optional(write.value.as_deref())?;
        let base = write.base.as_deref().unwrap_or_default();
        o.len(base.len())?;
        for (key, before) in write.unchanged.iter().zip(base) {
            o.bytes(key)?;
            o.optional(before.as_deref())?;
        }
    }
    let v = &r.versions;
    o.u32(v.command);
    o.len(v.sub_xids.len())?;
    for (subxact, xid) in &v.sub_xids {
        o.u32(*subxact);
        o.u64(*xid);
    }
    o.len(v.own.len())?;
    v.own.iter().for_each(|x| o.u64(*x));
    o.runs(&v.ended)?;
    o.runs(&v.moved_away)?;
    o.runs(&v.rekeyed)?;
    o.len(v.storages.len())?;
    for (relid, new) in &v.storages {
        o.u32(*relid);
        o.u64(new.id);
        o.u64(new.next);
    }
    o.len(v.moved.len())?;
    v.moved.iter().for_each(|relid| o.u32(*relid));
    o.len(r.marks.len())?;
    for m in &r.marks {
        o.storage_key(&m.key);
        o.u64(m.first);
        o.u64(m.last);
        o.u64(m.xid);
        o.mode(m.mode);
        o.u8(u8::from(m.ended.is_some()));
        o.u32(m.ended.unwrap_or(0));
    }
    o.len(r.announced.len())?;
    for (tag, subxact, item, value) in &r.announced {
        o.tag(tag)?;
        o.u32(subxact.0);
        o.u64(*item);
        o.bytes(value)?;
    }
    o.len(r.storage_changes.len())?;
    for (subxact, relid, change) in &r.storage_changes {
        o.u32(subxact.0);
        o.u32(*relid);
        o.u8(u8::from(*change == StorageChange::Frozen));
    }
    o.len(r.counters.len())?;
    for (relid, rowid, slot) in &r.counters {
        o.u32(*relid);
        o.u64(*rowid);
        o.u64(*slot);
    }
    o.u32(r.next_oid.unwrap_or(0));
    let c = &r.conflicts;
    o.len(c.reads.len())?;
    for range in &c.reads {
        o.bound(&range.lo)?;
        o.bound(&range.hi)?;
    }
    o.len(c.writes.len())?;
    for key in &c.writes {
        o.bytes(key)?;
    }
    o.len(c.searched.len())?;
    c.searched.iter().for_each(|index| o.u32(*index));
    o.len(c.keyed.len())?;
    c.keyed.iter().for_each(|index| o.u32(*index));
    o.len(r.range_deletes.len())?;
    for (start, end) in &r.range_deletes {
        o.bytes(start)?;
        o.bytes(end)?;
    }
    o.u64(r.features);
    Ok(o.0)
}

fn decode(gid: &str, bytes: &[u8]) -> Result<Record> {
    let mut i = In(bytes);
    let version = i.u8()?;
    if version != FORMAT_V1 && version != FORMAT {
        return Err(corrupted());
    }
    let (branch, database, owner) = (i.branch()?, i.u32()?, i.u32()?);
    let (xid, prepared_unix_us) = (i.u64()?, i.u64()?);
    let info = PreparedInfo { gid: gid.to_string(), xid, prepared_unix_us, owner, database, branch };
    let (id, generation) = (TxnId(i.u64()?), i.u64()?);
    let isolation = match i.u8()? {
        0 => IsolationLevel::ReadUncommitted,
        1 => IsolationLevel::ReadCommitted,
        2 => IsolationLevel::RepeatableRead,
        3 => IsolationLevel::Serializable,
        _ => return Err(corrupted()),
    };
    let locks = i.many(|r| Ok((r.tag()?, r.mode()?, SubXactId(r.u32()?))))?;
    let overlay = i.many(|r| Ok((r.bytes()?, r.optional()?)))?;
    let guarded = i.many(|r| {
        let (key, value) = (r.bytes()?, r.optional()?);
        let (unchanged, base): (Vec<_>, Vec<_>) = r.many(|r| Ok((r.bytes()?, r.optional()?)))?.into_iter().unzip();
        Ok(GuardedWrite { key, value, unchanged, base: Some(base) })
    })?;
    let versions = TxnVersions {
        command: i.u32()?,
        sub_xids: i.many(|r| Ok((r.u32()?, r.u64()?)))?.into_iter().collect::<BTreeMap<_, _>>(),
        own: i.many(In::u64)?.into_iter().collect::<BTreeSet<_>>(),
        ended: i.runs()?,
        moved_away: i.runs()?,
        rekeyed: i.runs()?,
        storages: i
            .many(|r| Ok((r.u32()?, NewStorage { id: r.u64()?, next: r.u64()?, fill: Default::default() })))?
            .into_iter()
            .collect(),
        // Forgotten by a restart: its line pointers stay until VACUUM.
        heap_only: Default::default(),
        // No trigger runs when a transaction is prepared.
        pinned: Default::default(),
        moved: i.many(In::u32)?.into_iter().collect(),
        command_used: false,
        combos: HashMap::new(),
    };
    let marks = i.many(|r| {
        let (key, first, last, xid, mode) = (r.storage_key()?, r.u64()?, r.u64()?, r.u64()?, r.mode()?);
        if first > last || (last - first) >= MAX_MARK_SPAN {
            return Err(corrupted());
        }
        let (ended, cid) = (r.u8()? != 0, r.u32()?);
        Ok(Marked { key, first, last, xid, mode, ended: ended.then_some(cid) })
    })?;
    let announced = i.many(|r| Ok((r.tag()?, SubXactId(r.u32()?), r.u64()?, r.bytes()?)))?;
    let storage_changes = i.many(|r| {
        let (subxact, relid) = (SubXactId(r.u32()?), r.u32()?);
        let change = if r.u8()? == 0 { StorageChange::Emptied } else { StorageChange::Frozen };
        Ok((subxact, relid, change))
    })?;
    let counters = i.many(|r| Ok((r.u32()?, r.u64()?, r.u64()?)))?;
    let next_oid = Some(i.u32()?).filter(|o| *o != 0);
    let conflicts = PreparedReads {
        reads: i.many(|r| Ok(KeyRange { lo: r.bound()?, hi: r.bound()? }))?,
        writes: i.many(In::bytes)?.into_iter().collect(),
        searched: i.many(In::u32)?,
        keyed: i.many(In::u32)?,
    };
    let (range_deletes, features) = if version >= FORMAT {
        let rd = i.many(|r| Ok((r.bytes()?, r.bytes()?)))?;
        let feat = i.u64()?;
        (rd, feat)
    } else {
        (Vec::new(), 0)
    };
    if !i.0.is_empty() {
        return Err(corrupted());
    }
    Ok(Record {
        info,
        id,
        generation,
        isolation,
        locks,
        overlay,
        range_deletes,
        features,
        guarded,
        versions,
        marks,
        announced,
        storage_changes,
        counters,
        next_oid,
        conflicts,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::options::{EngineOptions, SessionRequest};
    use pgarbor_storage::MemVfs;
    use std::path::Path;

    #[test]
    fn for_each_transaction_session_and_prepared_has_any() {
        let opts = EngineOptions { vfs: Some(Arc::new(MemVfs::new())), ..EngineOptions::default() };
        let engine = Engine::create(Path::new("/twophase-unit.pga"), &opts).unwrap();
        assert!(!engine.prepared.has_any());
        let s1 = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
        let s2 = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
        let mut seen_ids = Vec::new();
        engine.for_each_transaction_session(|s| seen_ids.push(s.id));
        assert_eq!(seen_ids.len(), 2);
        assert!(seen_ids.contains(&s1.id()));
        assert!(seen_ids.contains(&s2.id()));

        let mut txn = engine.begin(&s1, &TxnOptions::default()).unwrap();
        txn.begin_statement().unwrap();
        let active_id = txn.id;
        assert!(engine.running_transactions().contains(&active_id));
        txn.prepare_two_phase("g1", 10, 4).unwrap();
        assert!(engine.prepared.has_any());
        assert!(engine.running_transactions().contains(&active_id));
        engine.finish_prepared("g1", false).unwrap();
        assert!(!engine.prepared.has_any());
        assert!(!engine.running_transactions().contains(&active_id));
    }

    #[test]
    fn prepared_preserves_range_deletes_and_features() {
        use pgarbor_common::{KvRead, KvWrite};
        let opts = EngineOptions { vfs: Some(Arc::new(MemVfs::new())), ..EngineOptions::default() };
        let engine = Engine::create(Path::new("/twophase-rd.pga"), &opts).unwrap();
        let s1 = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
        let main_id = engine.branches().get(&pgarbor_branches::BranchRef::name("main")).unwrap().id;
        let db = pgarbor_branches::POSTGRES_DATABASE_OID;

        let mut seed = engine.begin(&s1, &TxnOptions::default()).unwrap();
        seed.begin_statement().unwrap();
        seed.kv("INSERT").put(b"t:1", b"a").unwrap();
        seed.kv("INSERT").put(b"t:2", b"b").unwrap();
        seed.kv("INSERT").put(b"t:9", b"keep").unwrap();
        seed.commit().unwrap();

        let mut txn = engine.begin(&s1, &TxnOptions::default()).unwrap();
        txn.begin_statement().unwrap();
        txn.overlay.delete_range(b"t:1", b"t:5").unwrap();
        txn.wrote = true;
        txn.request_xid();
        txn.features |= pgarbor_storage::format::FEATURE_LONG_KEYS;
        txn.prepare_two_phase("g_rd", 10, 4).unwrap();

        engine.finish_prepared("g_rd", true).unwrap();

        let head = engine.branch_head(&main_id, db).unwrap();
        assert_eq!(head.tree.get(b"t:1").unwrap(), None);
        assert_eq!(head.tree.get(b"t:2").unwrap(), None);
        assert_eq!(head.tree.get(b"t:9").unwrap(), Some(b"keep".to_vec()));
        assert_ne!(head.snapshot.superblock().feature_flags & pgarbor_storage::format::FEATURE_LONG_KEYS, 0);
    }

    #[test]
    fn decode_rejects_inverted_or_huge_mark_ranges() {
        let key = StorageKey { branch: BranchId([1; 16]), database: 5, relid: 100, storage: 1 };
        let base = Record {
            info: PreparedInfo {
                gid: "g".into(),
                xid: 1,
                prepared_unix_us: 0,
                owner: 10,
                database: 5,
                branch: BranchId([1; 16]),
            },
            id: TxnId(1),
            generation: 1,
            isolation: IsolationLevel::ReadCommitted,
            locks: Vec::new(),
            overlay: Vec::new(),
            range_deletes: Vec::new(),
            features: 0,
            guarded: Vec::new(),
            versions: TxnVersions::default(),
            marks: vec![Marked { key, first: 10, last: 5, xid: 1, mode: LockMode::ForUpdate, ended: None }],
            announced: Vec::new(),
            storage_changes: Vec::new(),
            counters: Vec::new(),
            next_oid: None,
            conflicts: PreparedReads::default(),
        };
        let encoded = encode(&base).unwrap();
        assert!(decode("g", &encoded).is_err(), "inverted mark range must fail decode");

        let mut huge = base;
        huge.marks[0].first = 0;
        huge.marks[0].last = u64::MAX;
        let encoded_huge = encode(&huge).unwrap();
        assert!(decode("g", &encoded_huge).is_err(), "huge mark range must fail decode");
    }

    #[test]
    fn finish_prepared_resets_busy_on_error() {
        use pgarbor_common::KvWrite;
        let opts = EngineOptions { vfs: Some(Arc::new(MemVfs::new())), ..EngineOptions::default() };
        let engine = Engine::create(Path::new("/twophase-busy.pga"), &opts).unwrap();
        let s1 = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
        let mut txn = engine.begin(&s1, &TxnOptions::default()).unwrap();
        txn.begin_statement().unwrap();
        txn.kv("INSERT").put(b"k", b"v").unwrap();
        txn.prepare_two_phase("g_busy", 10, 4).unwrap();
        // Force a decode/resolution error path while ensuring `busy` is not left stuck true.
        engine.prepared.lock().held.get_mut("g_busy").unwrap().as_mut().unwrap().busy = false;
        let res = engine.finish_prepared("missing_gid", true);
        assert!(res.is_err());
        assert!(!engine.prepared.lock().held.get("g_busy").unwrap().as_ref().unwrap().busy);
        engine.finish_prepared("g_busy", false).unwrap();
    }
}
