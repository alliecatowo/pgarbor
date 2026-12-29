//! Engine-wide sequence state cache and the non-transactional "mini-commit" (TXN-13).
//! Lease CORE-13 (sonnet).
//!
//! # Where state lives
//! - Durable: key `seq_key(relid)` in the sequence's database tree of the branch head.
//! - In memory: `SequenceStore.entries[(branch, db, relid)]` = the visible `SequenceState`
//!   (what PG keeps in the shared buffer). Loaded on first use from the LATEST branch head
//!   (`engine.branch_head`), never from a transaction snapshot (sequences are non-transactional).
//!
//! # nextval(txn, relid, params)
//! 1. `txn.check_not_failed()`; read-only txn → `error::read_only_transaction("nextval()")`
//!    (oracle: 25006 `cannot execute nextval() in a read-only transaction`).
//! 2. Session CACHE range non-empty → pop front, record currval/lastval, return (no shared state).
//! 3. Created-in-this-transaction case: the txn's overlay holds `Some(state)` for `seq_key(relid)`
//!    and the latest head has no such key → advance that overlay state and write it back with
//!    `overlay.put_unlogged` (the sequence vanishes on rollback; nextval survives ROLLBACK TO).
//! 4. Else lock `entries` (one Mutex), load the entry if absent (`force_log = true` on first load
//!    in this process), `state::advance(..)`; if `persist` is Some, check the branch state and
//!    generation against the latest directory snapshot (55000 if reset/deleted) and record `persist`
//!    in `SeqEntry.pending_persist` without running a mini-commit. The pending ceiling is bundled
//!    into the next durable commit on `(branch, database)` (row commit, standalone `nextval` commit
//!    that observed a pending ceiling, `PREPARE TRANSACTION`, or `setval`), keeping `entries` held
//!    across `w.commit()` so a failed commit leaves the pending ceiling intact.
//! 5. Update the entry, push extras into the session CACHE range, record currval/lastval (and
//!    `pending_txn` when the sequence has a pending ceiling).
//!
//! # setval(txn, relid, params, value, is_called)
//! Read-only → 25006 `cannot execute setval() in a read-only transaction`. `validate_setval`;
//! persist immediately via mini-commit (PG WAL-logs every setval), piggybacking any other pending
//! ceilings on `(branch, database)`; clear this session's CACHE range for the sequence; record
//! currval (PG sets currval to the setval value, lastval is untouched).
//!
//! # Transactional DDL helpers (write into the txn overlay through `TxnKv`, NOT mini-commits)
//! `create(txn, relid, params)` → put `initial(start)`; `restart(txn, relid, value)` (ALTER SEQUENCE
//! RESTART) → put `initial(value)`; `drop(txn, relid)` → delete key. On COMMIT, `commit.rs` calls
//! `invalidate_keys` so cached entries reload from the new head.
//!
//! # Lock order (CONTRACT, deadlock-free)
//! `SequenceStore.entries` mutex BEFORE the container writer (`begin_write`). nextval/setval
//! mini-commits take `entries` then `begin_write`; the engine's branch operations take
//! `lock_entries()` FIRST, then `begin_write`, then call `flush_branch` with the guard. Never call
//! `begin_write` and then lock `entries`. `invalidate_keys` locks `entries` alone and must not be
//! called while holding a `WriteTxn` (commit.rs calls it after `w.commit()` consumed the writer).
//!
//! # Branch operations
//! `flush_branch(entries, w, ctx, id)`: before a branch head is copied (fork, snapshot, reset target,
//! recovery snapshot, export) or retired (delete), write every cached entry of `id` as its VISIBLE
//! state (not the logged-ahead image) into the branch's database trees inside the caller's write txn
//! and publish the new roots there, so the copy starts exactly at the source's last value (RFC 001 §9
//! "fork copies state at the branch snapshot"). The entries stay cached: once the caller has tried
//! to commit it drops them (`forget_entries`), so the next nextval reloads with `force_log` and
//! re-reserves ahead - never reissuing a value. If the caller gives up before committing, the
//! entries remain valid and no value is skipped.
//! `flush_all(engine)`: clean shutdown writes visible states of all branches in one commit (PG's
//! shutdown checkpoint), so a clean reopen shows `log_cnt` as before.
use crate::attempt::SequenceCall;
use crate::engine::Engine;
use crate::error as core_error;
use crate::sequence::state::{self, seq_key, Advance, SequenceParams, SequenceState};
use crate::txn::Txn;
use pgarbor_branches::ops::{self, OpCtx};
use pgarbor_branches::{directory, error as branch_error, BranchRecord, BranchState};
use pgarbor_common::{BranchId, CommitSeq, KvRead, KvWrite, Oid, PageId, PgError, RelId, Result};
use pgarbor_storage::format::superblock::now_unix_ms;
use pgarbor_storage::{WriteBatch, WriteTxn};
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};

/// A branch's sequence state change, to reconcile under the sequence cache lock at row commit.
#[derive(Clone, Debug)]
pub struct SequenceMerge {
    pub relid: RelId,
    pub params: SequenceParams,
    pub before: (i64, bool),
    pub after: (i64, bool),
}

impl SequenceMerge {
    pub fn resolve(&self, current: (i64, bool)) -> Result<Option<SequenceState>> {
        if self.before == self.after {
            return Ok(None);
        }
        if current != self.before {
            // A cycling sequence has no "further" value: even equal end states mean both sides
            // handed out the same values.
            if self.params.cycle {
                return Err(PgError::new(pgarbor_common::SqlState::SERIALIZATION_FAILURE,
                    format!("cycling sequence {} advanced on both sides", self.params.name)));
            }
            if current == self.after {
                return Ok(None);
            }
            let further = if self.params.increment > 0 {
                current > self.after
            } else {
                current.0 < self.after.0 || (current.0 == self.after.0 && current.1 && !self.after.1)
            };
            if further {
                return Ok(None);
            }
        }
        state::validate_setval(&self.params, self.after.0, self.after.1).map(Some)
    }
}

/// Reconcile using the current visible value while the cache lock is held, then stage the result in
/// the same transaction overlay as the rows. The commit owns the guard until durability.
pub(crate) fn stage_merges(txn: &mut Txn, entries: &SeqEntries, merges: &[SequenceMerge]) -> Result<u64> {
    let mut written = 0;
    for merge in merges {
        let key = SeqCacheKey { branch: txn.branch, database: txn.database, relid: merge.relid };
        let current = match entries.get(&key) {
            Some(entry) => entry.state,
            None => load_from_head(&txn.engine, &key.branch, key.database, key.relid)?,
        };
        if let Some(next) = merge.resolve((current.last_value, current.is_called))? {
            txn.overlay.put_unlogged(&seq_key(key.relid), &next.encode()?)?;
            txn.wrote = true;
            txn.request_xid();
            written += 1;
        }
    }
    Ok(written)
}

/// The cache map type guarded by `SequenceStore::entries`.
pub type SeqEntries = HashMap<SeqCacheKey, SeqEntry>;

// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SeqCacheKey {
    pub branch: BranchId,
    pub database: Oid,
    pub relid: RelId,
}

// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SeqEntry {
    /// Visible state.
    pub state: SequenceState,
    /// Deferred durability ceiling produced by `state::advance` (PG SEQ_LOG_VALS), flushed into
    /// the next durable commit for `(branch, database)` instead of issuing a mini-commit.
    pub(crate) pending_persist: Option<SequenceState>,
}

// CONTRACT
#[derive(Debug, Default)]
pub struct SequenceStore {
    pub(crate) entries: Mutex<SeqEntries>,
    /// True whenever at least one entry in `entries` may have `pending_persist.is_some()`.
    /// Callers that mutate `entries` outside this module must call `mark_pending()` when inserting
    /// a `pending_persist = Some(..)` entry.
    has_any_pending: AtomicBool,
    /// How often the reserved session CACHE values of a sequence were revoked. A leaf lock.
    revocations: RwLock<HashMap<SeqCacheKey, u64>>,
}

impl SequenceStore {
    pub fn new() -> SequenceStore {
        SequenceStore::default()
    }

    /// Fast lock-free check for whether any cached sequence entry may have a pending ceiling.
    ///
    /// Note: callers outside this module that insert `pending_persist: Some(..)` directly through
    /// `lock_entries()` must call [`Self::mark_pending`] before releasing the guard.
    pub(crate) fn has_any_pending(&self) -> bool {
        self.has_any_pending.load(Ordering::Acquire)
    }

    /// Record that at least one entry in `entries` has a pending durability ceiling.
    pub(crate) fn mark_pending(&self) {
        self.has_any_pending.store(true, Ordering::Release);
    }

    /// Recompute `has_any_pending` while holding `entries`.
    pub(crate) fn refresh_has_any_pending(&self, entries: &SeqEntries) {
        let any = entries.values().any(|e| e.pending_persist.is_some());
        self.has_any_pending.store(any, Ordering::Release);
    }

    /// Lock the cache (first step of the lock order in the module docs).
    pub fn lock_entries(&self) -> MutexGuard<'_, SeqEntries> {
        self.entries.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// See module docs. `entries` is the guard from `lock_entries()`, taken BEFORE `w` was begun.
    /// `id` must be an active branch.
    pub fn flush_branch(entries: &SeqEntries, w: &mut WriteTxn<'_>, ctx: &OpCtx, id: &BranchId) -> Result<()> {
        if !entries.keys().any(|k| k.branch == *id) {
            return Ok(());
        }
        let dir = w.directory_root();
        let rec = directory::load_record(&w.tree(dir), id)?.ok_or_else(|| branch_error::branch_id_not_found(id))?;
        let roots = flush_roots(entries, w, &rec)?;
        if roots.is_empty() {
            return Ok(());
        }
        let new_dir = {
            let mut t = w.tree(dir);
            for (db, root) in roots {
                ops::advance_head(&mut t, ctx, id, rec.generation, db, root)?;
            }
            t.root()
        };
        w.set_directory_root(new_dir);
        Ok(())
    }

    /// Make every session discard the values it has reserved from `key`: a branch merge may have
    /// brought in rows that already use them. Call with the `entries` guard held.
    pub(crate) fn revoke_reservations(&self, key: SeqCacheKey) {
        *self.revocations.write().unwrap_or_else(|e| e.into_inner()).entry(key).or_default() += 1;
    }

    fn revocation(&self, key: &SeqCacheKey) -> u64 {
        self.revocations.read().unwrap_or_else(|e| e.into_inner()).get(key).copied().unwrap_or(0)
    }

    /// Drop the cached entries of a branch (the guard is the caller's).
    pub fn forget_entries(entries: &mut SeqEntries, branch: &BranchId) {
        entries.retain(|k, _| k.branch != *branch);
    }

    /// Drop cached entries whose `seq_key` appears in `keys` (committed DDL on sequences).
    pub fn invalidate_keys(&self, branch: &BranchId, database: Oid, keys: &[RelId]) {
        let mut m = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let mut removed_pending = false;
        for relid in keys {
            if let Some(old) = m.remove(&SeqCacheKey { branch: *branch, database, relid: *relid }) {
                removed_pending |= old.pending_persist.is_some();
            }
        }
        if removed_pending {
            self.refresh_has_any_pending(&m);
        }
    }

    /// Pending durability ceilings for `(branch, database)`, excluding `exclude` (keys written by
    /// the committing transaction's own overlay or `setval`).
    pub(crate) fn pending_for(
        entries: &SeqEntries,
        branch: &BranchId,
        database: Oid,
        exclude: &[RelId],
    ) -> Vec<(RelId, SequenceState)> {
        let mut out = Vec::new();
        for (k, e) in entries.iter() {
            if k.branch == *branch
                && k.database == database
                && !exclude.contains(&k.relid)
                && let Some(p) = e.pending_persist
            {
                out.push((k.relid, p));
            }
        }
        if out.len() > 1 {
            out.sort_by_key(|(relid, _)| *relid);
        }
        out
    }

    /// Clear pending ceilings after the storage commit that persisted them succeeded.
    /// Caller must hold the same `entries` guard taken before `pending_for`.
    pub(crate) fn clear_pending(
        &self,
        entries: &mut SeqEntries,
        branch: &BranchId,
        database: Oid,
        flushed: &[(RelId, SequenceState)],
    ) {
        let mut cleared = false;
        for &(relid, _) in flushed {
            if let Some(e) = entries.get_mut(&SeqCacheKey { branch: *branch, database, relid })
                && e.pending_persist.take().is_some()
            {
                cleared = true;
            }
        }
        if cleared {
            self.refresh_has_any_pending(entries);
        }
    }

    /// Whether `txn`'s session observed a pending sequence ceiling during `txn`.
    pub(crate) fn session_has_pending(&self, txn: &Txn) -> bool {
        lock_session(txn).pending_txn == Some(txn.id)
    }

    /// Clear `txn`'s pending-sequence marker on its session after commit or prepare.
    pub(crate) fn clear_session_pending(&self, txn: &Txn) {
        let mut s = lock_session(txn);
        if s.pending_txn == Some(txn.id) {
            s.pending_txn = None;
        }
    }

    /// Clean-shutdown flush (module docs).
    pub fn flush_all(&self, engine: &Engine) -> Result<()> {
        if engine.is_read_only() {
            return Ok(());
        }
        let mut entries = self.lock_entries();
        if entries.is_empty() {
            return Ok(());
        }
        let mut branches: Vec<BranchId> = Vec::new();
        for k in entries.keys() {
            if !branches.contains(&k.branch) {
                branches.push(k.branch);
            }
        }
        let mut w = engine.container().begin_write()?;
        let ctx = OpCtx { commit_seq: w.commit_seq(), now_unix_ms: now_unix_ms() };
        let before = w.directory_root();
        for id in branches {
            let dir = w.directory_root();
            // The entries of a branch deleted meanwhile have nowhere to go.
            let active = directory::load_record(&w.tree(dir), &id)?.is_some_and(|r| r.is_active());
            if active {
                Self::flush_branch(&entries, &mut w, &ctx, &id)?;
            }
        }
        if w.directory_root() != before {
            w.commit()?;
        } else {
            w.abort();
        }
        entries.clear();
        self.has_any_pending.store(false, Ordering::Release);
        Ok(())
    }
}

fn missing_state(relid: RelId) -> PgError {
    PgError::internal(format!("sequence state for relation {relid} is missing"))
}

fn lock_session(txn: &Txn) -> MutexGuard<'_, state::SessionSequences> {
    txn.session.sequences.lock().unwrap_or_else(|e| e.into_inner())
}

/// Load a sequence's durable state from the LATEST head of the branch (never a txn snapshot).
fn load_from_head(engine: &Engine, branch: &BranchId, db: Oid, relid: RelId) -> Result<SequenceState> {
    let head = engine.branch_head(branch, db)?;
    match head.tree.get(&seq_key(relid))? {
        Some(bytes) => SequenceState::decode(relid, &bytes),
        None => Err(missing_state(relid)),
    }
}

/// State of `relid` as held by the transaction's own overlay, if the overlay mentions it.
/// `Ok(None)` = overlay silent; a tombstone means the sequence was dropped in this transaction.
fn overlay_state(txn: &Txn, relid: RelId) -> Result<Option<SequenceState>> {
    match txn.overlay.get(&seq_key(relid)) {
        None => Ok(None),
        Some(None) => Err(missing_state(relid)),
        Some(Some(bytes)) => SequenceState::decode(relid, bytes).map(Some),
    }
}

/// The state a detached transaction advances from: its own, else a copy of the shared one.
fn detached_state(txn: &Txn, relid: RelId) -> Result<Option<SequenceState>> {
    let Some(detached) = &txn.detached_sequences else { return Ok(None) };
    if let Some(state) = detached.get(&relid) {
        return Ok(Some(*state));
    }
    if let Some(state) = overlay_state(txn, relid)? {
        return Ok(Some(state));
    }
    let ckey = SeqCacheKey { branch: txn.branch, database: txn.database, relid };
    match txn.engine.sequences().lock_entries().get(&ckey) {
        Some(entry) => Ok(Some(entry.state)),
        None => load_from_head(&txn.engine, &ckey.branch, ckey.database, relid).map(Some),
    }
}

fn keep_detached(txn: &mut Txn, relid: RelId, state: SequenceState) {
    if let Some(detached) = &mut txn.detached_sequences {
        detached.insert(relid, state);
    }
}

/// Verify the branch is active, still at `generation`, and contains `db` without taking the writer.
/// Caller holds the `entries` lock so this is serialized with branch reset and delete.
fn check_branch_generation(engine: &Engine, branch: &BranchId, generation: u64, db: Oid) -> Result<()> {
    let snap = engine.container().snapshot();
    let rec = directory::load_record(&snap.directory(), branch)?.ok_or_else(|| branch_error::branch_id_not_found(branch))?;
    if rec.state != BranchState::Active {
        return Err(branch_error::branch_deleted(&rec.name, &rec.id));
    }
    if rec.generation != generation {
        return Err(core_error::branch_changed_under_transaction(&rec.name));
    }
    if rec.database_root(db).is_none() {
        return Err(core_error::database_not_in_branch(db, &rec.name));
    }
    Ok(())
}

/// Durably write `primary` plus any existing `pending` sequence states in one storage commit onto
/// the head of `branch`, provided it was not reset since the transaction began (`generation`).
/// Caller holds the `entries` lock.
fn mini_commit(
    engine: &Engine,
    branch: &BranchId,
    generation: u64,
    db: Oid,
    primary: (RelId, SequenceState),
    pending: &[(RelId, SequenceState)],
) -> Result<CommitSeq> {
    let mut w = engine.container().begin_write()?;
    let dir = w.directory_root();
    let rec = directory::load_record(&w.tree(dir), branch)?.ok_or_else(|| branch_error::branch_id_not_found(branch))?;
    if rec.state != BranchState::Active {
        return Err(branch_error::branch_deleted(&rec.name, &rec.id));
    }
    if rec.generation != generation {
        return Err(core_error::branch_changed_under_transaction(&rec.name));
    }
    let root = rec.database_root(db).ok_or_else(|| core_error::database_not_in_branch(db, &rec.name))?;
    let mut batch = WriteBatch::new();
    for &(relid, st) in pending {
        let key = seq_key(relid);
        if w.get(root, &key)?.is_some() {
            batch.put(&key, &st.encode()?);
        }
    }
    batch.put(&seq_key(primary.0), &primary.1.encode()?);
    let new_root = w.apply(root, &batch)?;
    let ctx = OpCtx { commit_seq: w.commit_seq(), now_unix_ms: now_unix_ms() };
    let new_dir = {
        let mut t = w.tree(dir);
        ops::advance_head(&mut t, &ctx, branch, rec.generation, db, new_root)?;
        t.root()
    };
    w.set_directory_root(new_dir);
    w.commit()
}

/// Write the visible state of every cached entry of `rec.id` into the database trees inside `w`.
/// Returns the new root per database that changed. Entries whose key no longer exists (dropped
/// sequence) or whose stored bytes already match are skipped.
fn flush_roots(entries: &SeqEntries, w: &mut WriteTxn<'_>, rec: &BranchRecord) -> Result<Vec<(Oid, PageId)>> {
    let mut by_db: BTreeMap<Oid, Vec<(RelId, SequenceState)>> = BTreeMap::new();
    for (k, e) in entries.iter() {
        if k.branch == rec.id {
            by_db.entry(k.database).or_default().push((k.relid, e.state));
        }
    }
    let mut roots = Vec::new();
    for (db, items) in by_db {
        let root = match rec.database_root(db) {
            Some(r) => r,
            None => continue,
        };
        let mut batch = WriteBatch::new();
        for (relid, st) in items {
            let key = seq_key(relid);
            let encoded = st.encode()?;
            match w.get(root, &key)? {
                None => continue,
                Some(existing) if existing == encoded => continue,
                Some(_) => {}
            }
            batch.put(&key, &encoded);
        }
        if batch.is_empty() {
            continue;
        }
        roots.push((db, w.apply(root, &batch)?));
    }
    Ok(roots)
}

/// Record the result of a nextval in the session memory (currval / lastval / CACHE range).
fn record_advance(txn: &Txn, skey: (Oid, RelId), adv: &Advance, has_pending: bool, revocation: u64) {
    let mut guard = lock_session(txn);
    let s = &mut *guard;
    if has_pending {
        s.pending_txn = Some(txn.id);
    }
    if !adv.cached.is_empty() {
        s.cached_at.insert(skey, revocation);
        s.cached.entry(skey).or_default().extend(adv.cached.iter().copied());
    }
    s.last.insert(skey, adv.value);
    s.lastval = Some(skey);
}

impl Txn {
    /// From now on `nextval` and `setval` in this transaction work on private copies of the
    /// sequences, which are discarded with it. For replaying rows whose sequence use has already
    /// happened, where only [`SequenceMerge`] may move a sequence.
    pub fn detach_sequences(&mut self) {
        self.detached_sequences.get_or_insert_with(Default::default);
    }
}

/// Whether the state of `relid` is one that the statement's attempt wrote and still sees: abandoning the attempt
/// discards it, so what is drawn from it is not remembered.
fn discarded_with_attempt(txn: &Txn, relid: RelId) -> Result<bool> {
    Ok(txn.sequence_rewritten(relid) && overlay_state(txn, relid)?.is_some())
}

/// `nextval(regclass)`.
pub fn nextval(txn: &mut Txn, relid: RelId, params: &SequenceParams) -> Result<i64> {
    let discarded = discarded_with_attempt(txn, relid)?;
    let repeated = match discarded {
        true => None,
        false => txn.repeat_sequence_call(relid, |c| matches!(c, SequenceCall::Next(_))),
    };
    if let Some(SequenceCall::Next(value)) = repeated {
        let skey = (txn.database, relid);
        let mut s = lock_session(txn);
        s.last.insert(skey, value);
        s.lastval = Some(skey);
        return Ok(value);
    }
    let value = advance(txn, relid, params)?;
    if !discarded {
        txn.record_sequence_call(relid, SequenceCall::Next(value));
    }
    Ok(value)
}

fn advance(txn: &mut Txn, relid: RelId, params: &SequenceParams) -> Result<i64> {
    txn.check_not_failed()?;
    // The caller sets `temp_writes` for a temporary sequence, which read-only transactions may advance.
    if !txn.temp_writes {
        txn.check_writable("nextval()")?;
    }
    let skey = (txn.database, relid);

    if let Some(cur) = detached_state(txn, relid)? {
        let adv = state::advance(&cur, params, false)?;
        keep_detached(txn, relid, adv.state);
        let mut s = lock_session(txn);
        s.last.insert(skey, adv.value);
        s.lastval = Some(skey);
        return Ok(adv.value);
    }

    let ckey = SeqCacheKey { branch: txn.branch, database: txn.database, relid };
    // Session CACHE range first: no shared sequence state involved unless a pending ceiling exists.
    let cached_hit = {
        let mut guard = lock_session(txn);
        let s = &mut *guard;
        if s.cached_at.get(&skey).is_some_and(|at| *at != txn.engine.sequences().revocation(&ckey)) {
            s.cached.remove(&skey);
        }
        let popped = s.cached.get_mut(&skey).and_then(|q| q.pop_front());
        if let Some(v) = popped {
            s.last.insert(skey, v);
            s.lastval = Some(skey);
        }
        popped
    };
    if let Some(v) = cached_hit {
        // If this cached value is still backed by a `pending_persist` ceiling (e.g. the previous
        // transaction that populated `cached` rolled back), mark `pending_txn` on this transaction
        // so committing it persists the ceiling before returning.
        if txn.engine.sequences().has_any_pending() {
            let has_pending = txn
                .engine
                .sequences()
                .lock_entries()
                .get(&ckey)
                .is_some_and(|e| e.pending_persist.is_some());
            if has_pending {
                lock_session(txn).pending_txn = Some(txn.id);
            }
        }
        return Ok(v);
    }

    // Sequence created or restarted by this very transaction: its state lives in the overlay.
    if let Some(cur) = overlay_state(txn, relid)? {
        let adv = state::advance(&cur, params, false)?;
        txn.overlay.put_unlogged(&seq_key(relid), &adv.state.encode()?)?;
        record_advance(txn, skey, &adv, false, txn.engine.sequences().revocation(&ckey));
        return Ok(adv.value);
    }

    let engine = Arc::clone(&txn.engine);
    let (adv, has_pending, revocation) = {
        let mut entries = engine.sequences().lock_entries();
        let (cur, prev_pending, force_log) = match entries.get(&ckey) {
            Some(e) => (e.state, e.pending_persist, false),
            None => (load_from_head(&engine, &ckey.branch, ckey.database, relid)?, None, true),
        };
        let adv = state::advance(&cur, params, force_log)?;
        let pending_persist = if adv.persist.is_some() {
            // Check branch liveness/generation before handing out values; durability is deferred
            // to the next commit on (branch, database) (no mini-commit fsync per 32 nextvals).
            check_branch_generation(&engine, &ckey.branch, txn.generation, ckey.database)?;
            adv.persist
        } else {
            prev_pending
        };
        let has_pending = pending_persist.is_some();
        entries.insert(ckey, SeqEntry { state: adv.state, pending_persist });
        if has_pending {
            engine.sequences().mark_pending();
        }
        // Read under `entries`, so a merge cannot fall between the reservation and this count.
        (adv, has_pending, engine.sequences().revocation(&ckey))
    };
    record_advance(txn, skey, &adv, has_pending, revocation);
    Ok(adv.value)
}

/// `setval(regclass, bigint [, boolean])`; returns `value`.
pub fn setval(txn: &mut Txn, relid: RelId, params: &SequenceParams, value: i64, is_called: bool) -> Result<i64> {
    txn.check_not_failed()?;
    // The caller sets `temp_writes` for a temporary sequence, which read-only transactions may advance.
    if !txn.temp_writes {
        txn.check_writable("setval()")?;
    }
    let new_state = state::validate_setval(params, value, is_called)?;
    let skey = (txn.database, relid);

    let call = SequenceCall::Set { value, is_called };
    // An abandoned attempt that set it has moved it on since: that is not set back.
    let discarded = discarded_with_attempt(txn, relid)?;
    let repeated = !discarded && txn.repeat_sequence_call(relid, |c| c == call).is_some();
    if !repeated && detached_state(txn, relid)?.is_some() {
        keep_detached(txn, relid, new_state);
    } else if repeated {
    } else if overlay_state(txn, relid)?.is_some() {
        txn.overlay.put_unlogged(&seq_key(relid), &new_state.encode()?)?;
    } else {
        let engine = Arc::clone(&txn.engine);
        let ckey = SeqCacheKey { branch: txn.branch, database: txn.database, relid };
        let mut entries = engine.sequences().lock_entries();
        // The sequence must exist durably before we write its key.
        if !entries.contains_key(&ckey) {
            load_from_head(&engine, &ckey.branch, ckey.database, relid)?;
        }
        let pending = SequenceStore::pending_for(&entries, &ckey.branch, ckey.database, &[relid]);
        mini_commit(&engine, &ckey.branch, txn.generation, ckey.database, (relid, new_state), &pending)?;
        engine.sequences().clear_pending(&mut entries, &ckey.branch, ckey.database, &pending);
        entries.insert(ckey, SeqEntry { state: new_state, pending_persist: None });
        engine.sequences().refresh_has_any_pending(&entries);
    }

    if !repeated && !discarded {
        txn.record_sequence_call(relid, call);
    }
    let mut guard = lock_session(txn);
    let s = &mut *guard;
    s.cached.remove(&skey);
    if is_called {
        s.last.insert(skey, value);
    }
    // setval sets this sequence's currval only; lastval() keeps naming the last nextval() sequence.
    Ok(value)
}

/// `currval(regclass)`: session memory only; absent → `state::currval_undefined(name)`.
pub fn currval(txn: &Txn, relid: RelId, name: &str) -> Result<i64> {
    let s = lock_session(txn);
    match s.last.get(&(txn.database, relid)) {
        Some(v) => Ok(*v),
        None => Err(state::currval_undefined(name)),
    }
}

/// `lastval()`: the sequence and its value from session memory; absent → `state::lastval_undefined()`.
/// The caller checks that the sequence still exists.
pub fn lastval(txn: &Txn) -> Result<(RelId, i64)> {
    let s = lock_session(txn);
    match s.lastval.and_then(|k| s.last.get(&k).map(|v| (k.1, *v))) {
        Some(last) => Ok(last),
        None => Err(state::lastval_undefined()),
    }
}

/// Visible state for `SELECT * FROM seq`: overlay (created in txn) → cached entry → latest head;
/// missing everywhere → XX000 `sequence state for relation <oid> is missing`.
pub fn read_state(txn: &Txn, relid: RelId) -> Result<SequenceState> {
    if let Some(st) = overlay_state(txn, relid)? {
        return Ok(st);
    }
    let ckey = SeqCacheKey { branch: txn.branch, database: txn.database, relid };
    {
        let entries = txn.engine.sequences().lock_entries();
        if let Some(e) = entries.get(&ckey) {
            return Ok(e.state);
        }
    }
    load_from_head(&txn.engine, &ckey.branch, ckey.database, relid)
}

/// CREATE SEQUENCE: transactional initial state (module docs).
pub fn create(txn: &mut Txn, relid: RelId, params: &SequenceParams) -> Result<()> {
    let bytes = SequenceState::initial(params.start).encode()?;
    txn.kv("CREATE SEQUENCE").put(&seq_key(relid), &bytes)?;
    txn.note_sequence_rewritten(relid);
    Ok(())
}

/// ALTER SEQUENCE ... RESTART [WITH v]: transactional (module docs).
pub fn restart(txn: &mut Txn, relid: RelId, value: i64) -> Result<()> {
    let bytes = SequenceState::initial(value).encode()?;
    txn.kv("ALTER SEQUENCE").put(&seq_key(relid), &bytes)?;
    txn.note_sequence_rewritten(relid);
    // PG forgets this session's unused cached numbers on RESTART.
    let skey = (txn.database, relid);
    lock_session(txn).cached.remove(&skey);
    Ok(())
}

/// DROP SEQUENCE: transactional delete of the state key.
pub fn drop(txn: &mut Txn, relid: RelId) -> Result<()> {
    txn.kv("DROP SEQUENCE").delete(&seq_key(relid)).map(|_| ())
}

#[cfg(test)]
#[path = "store_tests.rs"]
mod tests;
