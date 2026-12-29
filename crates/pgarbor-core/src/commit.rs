//! COMMIT protocol (TXN-04, ARCHITECTURE §7). Lease CORE-07 (opus).
//!
//! `Txn::commit(self)`:
//! 1. State Failed → `release_all()`, session activity cleared → `Ok(CommitOutcome::RolledBack)`
//!    (PG: COMMIT of an aborted block reports ROLLBACK).
//! 2. SSI: `ssi.pre_commit(&self)` (may raise 40001; ssi.rs). Runs for every commit, read-only too.
//! 3. Empty overlay and no database operation (read-only work) → NO storage write at all (no `begin_write`, no fsync, no
//!    CommitSeq bump): `ssi` finish, `release_all()` → `Committed{seq: None}`.
//! 4. `w = container.begin_write()` (the container's single writer; held briefly). Then
//!    `apply_commit_with_pending(&txn, &[], &mut w)`:
//!    a. `rec = directory::load_record(&w.tree(dir) .. )` — read the CURRENT branch record inside
//!    the write txn (heads may have moved since our snapshot; keys we wrote are locked by us,
//!    so applying our overlay to the newer head loses no update).
//!    b. Deleted, or `rec.generation != self.generation` → abort `w`, `release_all()`, return
//!    `error::branch_changed_under_transaction(name)` (never apply onto a foreign root).
//!    c. `old_root = rec.database_root(db)`; `new_root = w.apply(old_root, &overlay.to_batch()?)`.
//!    d. `ops::advance_head(&mut w.tree(dir), &OpCtx{commit_seq: w.commit_seq(), now},
//!       &branch, generation, db, new_root)`; `w.set_directory_root(new_dir)`.
//!    e. `seq = w.commit()?` — durable when Ok. Any Err (53100 disk full, 58030 I/O, poisoned) →
//!    the transaction is rolled back (`release_all()`) and the error returned (PG reports the
//!    error; nothing became visible).
//! 5. AFTER durability: `engine.sequences().invalidate_keys(branch, db, overlay space-2 keys)`
//!    (DROP SEQUENCE / ALTER SEQUENCE committed), then `release_all()` — releasing key locks only
//!    now guarantees a woken waiter's fresh head already contains our commit.
//! 6. Session activity: `xact_start_us = None`, `txn = None`, `backend_xid = None`.
//! 7. `Ok(Committed{seq: Some(seq)})`.
//!
//! Group commit (amendment `core-group-commit`): concurrent writing commits are coalesced by
//! `crate::group_commit::GroupCommit` into a single `WriteTxn`, freezing pages between members so
//! later CoW writes cannot overwrite earlier members' pages and isolating member-level errors by
//! rolling back only the failing member's checkpoint. Rare/special commits (sequence merges,
//! database template copies, `COMMIT PREPARED`, and read-only error paths) use `commit_direct`.
use crate::shared_keys::{is_shared_key, SHARED_DATABASE_OID};
use std::collections::BTreeMap;
use crate::error;
use crate::sequence::store::{SeqCacheKey, SeqEntries};
use crate::sequence::{self, SequenceMerge, SequenceStore};
use crate::txn::{DatabaseOp, DatabaseSource, Txn};
use crate::types::CommitOutcome;
use pgarbor_branches::record::BranchState;
use pgarbor_branches::{directory, ops, OpCtx};
use pgarbor_common::{CommitSeq, KvRead, Oid, RelId, Result, SpaceId};
use pgarbor_storage::batch::SortedRun;
use pgarbor_storage::{WriteBatch, WriteTxn};
use std::sync::Arc;
use pgarbor_common::time::{SystemTime, UNIX_EPOCH};

/// Pre-encoded `pgarbor_common::stats_keys::own_stats_stamp_key()` (space 3 + `cat:stats:own`).
const OWN_STATS_STAMP_KEY: [u8; 17] = [
    0, 0, 0, 3, b'c', b'a', b't', b':', b's', b't', b'a', b't', b's', b':', b'o', b'w', b'n',
];

impl crate::engine::Engine {
    /// Reserve `(xid, seq)` under the container writer lock so later commits cannot flush ahead of it.
    pub(crate) fn reserve_logical_commit(&self, xid: u64, seq: CommitSeq) {
        if !self.has_logical_slots() { return; }
        let pending = self.logical_pending.lock().unwrap_or_else(|e| e.into_inner());
        if pending.contains_key(&xid) {
            self.logical_committed.lock().unwrap_or_else(|e| e.into_inner()).insert(xid, (seq, false));
        }
    }

    /// Release an uncommitted reservation (keeps `logical_pending` intact for prepared retry).
    pub(crate) fn unreserve_logical_commit(&self, xid: u64) {
        let mut explicit = self.logical_committed.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(explicit.get(&xid), Some(&(_, false))) { explicit.remove(&xid); }
    }

    /// Record a read-only (`seq = None`) commit at the current head serialized against flushes.
    pub(crate) fn record_logical_committed_at_head(&self, xid: u64) {
        let _flush_guard = self.logical_flush_mu.lock().unwrap_or_else(|e| e.into_inner());
        self.record_logical_committed(xid, self.container().commit_seq());
    }
}

pub(crate) fn now_unix_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// Relation ids of the sequence-state keys (space 2, 8-byte keys) present in the overlay.
pub(crate) fn sequence_relids<'a>(keys: impl Iterator<Item = &'a Vec<u8>>) -> Vec<RelId> {
    let prefix = SpaceId::SEQUENCES.prefix();
    let mut out = Vec::new();
    for k in keys {
        if k.len() >= 8 && k[0..4] == prefix {
            let mut b = [0u8; 4];
            b.copy_from_slice(&k[4..8]);
            out.push(RelId::from_be_bytes(b));
        }
    }
    out
}

impl Txn {
    /// Clear the session activity fields owned by the transaction and wake slot waiters.
    pub(crate) fn clear_activity(&self) {
        self.session.update_activity(|a| {
            a.xact_start_us = None;
            a.txn = None;
            a.backend_xid = None;
            a.xid_commit_seq = None;
            a.wait = None;
        });
        self.engine.logical_slots().notify_writer_finished();
    }

    /// Roll back after a failed commit attempt: release everything, clear activity.
    pub(crate) fn abandon_commit(&mut self) {
        // A prepared transaction stays prepared, with its locks, until a `COMMIT PREPARED` succeeds.
        if self.prepared_gid.is_some() {
            self.finished = true;
            return;
        }
        if let Some(xid) = self.xid {
            self.engine.discard_logical_txn(xid.0);
        }
        crate::ssi::finish_txn(&*self, false);
        let _ = self.release_all();
        self.clear_activity();
    }

    /// Run post-durability cleanup after sequence pending ceilings and invalidated keys have
    /// already been updated in `SequenceStore`.
    pub(crate) fn finish_committed(mut self, seq: Option<CommitSeq>, slot_counters: &[(RelId, u64)]) -> Result<CommitOutcome> {
        let engine = Arc::clone(&self.engine);
        if let Some(mode) = self.session_sync_change.take() {
            engine.set_session_synchronous_commit(self.session.id, mode);
        }
        crate::ssi::finish_txn(&self, true);
        if let Some(xid) = self.xid {
            match seq {
                Some(s) => engine.record_logical_committed(xid.0, s),
                None => engine.record_logical_committed_at_head(xid.0),
            }
        }
        engine.sequences().clear_session_pending(&self);
        match seq {
            None => {
                self.stop_needing_rows();
                self.stats.finish(true);
                let r = self.release_all();
                self.clear_activity();
                engine.flush_checkpoint_if_needed()?;
                r?;
                Ok(CommitOutcome::Committed { seq: None })
            }
            Some(seq) => {
                self.slot_counters_saved(slot_counters);
                self.finish_versions(Some(seq));
                // The changed relations are still locked, so the newest head has them as this commit left them.
                engine.storage_changes.publish(self.branch, self.database, seq, &self.storage_changes, || {
                    engine.branch_head(&self.branch, self.database).ok().map(|head| (head.tree, head.shared))
                });
                // The commit is durable; a lock-release failure cannot undo it.
                self.stop_needing_rows();
                self.stats.finish(true);
                let _ = self.release_all();
                // 6. Session activity.
                self.clear_activity();
                engine.flush_checkpoint_if_needed()?;
                // 7.
                Ok(CommitOutcome::Committed { seq: Some(seq) })
            }
        }
    }

    /// COMMIT (module docs). Consumes the transaction.
    pub fn commit(self) -> Result<CommitOutcome> {
        self.commit_with_sequence_merges(&[]).map(|(outcome, _)| outcome)
    }

    /// Branch apply atomically reconciles the planned sequence changes with the row writes.
    pub fn commit_with_sequence_merges(mut self, merges: &[SequenceMerge]) -> Result<(CommitOutcome, u64)> {
        // 1. COMMIT of an aborted block rolls back.
        if self.state == crate::types::TxnState::Failed {
            crate::ssi::finish_txn(&self, false);
            if let Some(xid) = self.xid {
                self.engine.discard_logical_txn(xid.0);
            }
            let r = self.release_all();
            self.clear_activity();
            r?;
            return Ok((CommitOutcome::RolledBack, 0));
        }
        // 2. SSI hook (ssi.rs). Runs before the read-only shortcut: a read-only SERIALIZABLE
        //    transaction can still be the first committer that dooms a pivot.
        let engine = Arc::clone(&self.engine);
        if engine.ssi().is_active()
            && self.prepared_gid.is_none()
            && let Err(e) = engine.ssi().pre_commit(&self) {
                self.abandon_commit();
                return Err(e);
            }
        let copies = self.database_ops.iter().any(|op| matches!(op, DatabaseOp::Create { source: DatabaseSource::Copy(_), .. }));
        if !merges.is_empty() || self.prepared_gid.is_some() || copies || engine.is_read_only() {
            return self.commit_direct(merges);
        }
        let seq_relids = sequence_relids(self.overlay.as_map().keys());
        let nothing_staged = self.overlay.is_empty() && self.guarded.is_empty() && self.database_ops.is_empty();
        // 3. Nothing to write: no storage access at all, unless this transaction observed a
        //    pending sequence ceiling that still needs to become durable.
        if nothing_staged {
            if !engine.sequences().session_has_pending(&self) {
                return self.finish_committed(None, &[]).map(|o| (o, 0));
            }
            let has_pending = {
                let guard = engine.sequences().lock_entries();
                !SequenceStore::pending_for(&guard, &self.branch, self.database, &seq_relids).is_empty()
            };
            if !has_pending {
                return self.finish_committed(None, &[]).map(|o| (o, 0));
            }
        }
        // 4-7. Normal commits (and pending-ceiling-only commits) flow through group commit.
        engine.group_commit.commit(self, seq_relids, nothing_staged).map(|outcome| (outcome, 0))
    }

    /// Direct single-transaction commit path (steps 1-2 already executed by the caller).
    /// Used for branch-apply sequence merges, template database copies, `COMMIT PREPARED`, and
    /// read-only write errors.
    fn commit_direct(mut self, merges: &[SequenceMerge]) -> Result<(CommitOutcome, u64)> {
        let engine = Arc::clone(&self.engine);
        // Lock sequence keys before the cache mutex, so a transactional sequence change cannot
        // race with these staged writes. Regular nextval/setval use the same cache mutex.
        if !merges.is_empty() {
            self.check_writable("branch apply")?;
            for merge in merges {
                self.lock_key(&sequence::seq_key(merge.relid), crate::locks::LockMode::ForUpdate, crate::WaitPolicy::Block)?;
            }
        }
        let mut entries = (!merges.is_empty()).then(|| engine.sequences().lock_entries());
        let merged = match &entries {
            Some(guard) => match sequence::store::stage_merges(&mut self, guard, merges) {
                Ok(count) => count,
                Err(e) => {
                    self.abandon_commit();
                    return Err(e);
                }
            },
            None => 0,
        };
        // Parent sessions may still hold values the branch has used. Revoked before the commit is
        // durable: should it fail, the only cost is a gap.
        for merge in merges {
            engine.sequences().revoke_reservations(SeqCacheKey { branch: self.branch, database: self.database, relid: merge.relid });
        }
        let seq_relids = sequence_relids(self.overlay.as_map().keys());
        let copies = self.database_ops.iter().any(|op| matches!(op, DatabaseOp::Create { source: DatabaseSource::Copy(_), .. }));
        let nothing_staged = self.prepared_gid.is_none() && self.overlay.is_empty() && self.guarded.is_empty() && self.database_ops.is_empty();
        // 3. Nothing to write: no storage access at all, unless this transaction observed a
        //    pending sequence ceiling that still needs to become durable.
        let mut pending = Vec::new();
        if nothing_staged {
            if !engine.is_read_only() && engine.sequences().session_has_pending(&self) {
                let guard = entries.get_or_insert_with(|| engine.sequences().lock_entries());
                pending = SequenceStore::pending_for(guard, &self.branch, self.database, &seq_relids);
                if pending.is_empty() && merges.is_empty() {
                    entries = None;
                }
            }
            if pending.is_empty() {
                drop(entries);
                return self.finish_committed(None, &[]).map(|o| (o, merged));
            }
        } else if copies {
            // A database copy needs the template's visible sequence state in its tree.
            // The entries are locked before the writer.
            if entries.is_none() {
                entries = Some(engine.sequences().lock_entries());
            }
        } else if !engine.is_read_only() {
            let guard = entries.get_or_insert_with(|| engine.sequences().lock_entries());
            pending = SequenceStore::pending_for(guard, &self.branch, self.database, &seq_relids);
            if pending.is_empty() && merges.is_empty() {
                entries = None;
            }
        }

        // 4. Apply onto the current head inside the single writer and make it durable.
        // When `pending` is non-empty, `entries` remains locked across `w.commit()` so a failed
        // commit leaves `pending_persist` intact (including for cycling sequences).
        let mut w = match engine.container().begin_write() {
            Ok(w) => w,
            Err(e) => {
                self.abandon_commit();
                return Err(e);
            }
        };
        let applied = self.save_slot_counters().and_then(|saved| {
            flush_and_apply_owned(&mut self, entries.as_deref_mut().filter(|_| copies), &pending, &mut w)?;
            Ok(saved)
        });
        let slot_counters = match applied {
            Ok(saved) => saved,
            Err(e) => {
                w.abort();
                self.abandon_commit();
                return Err(e);
            }
        };
        // Lets a snapshot tell that this id is finished as soon as the head shows the commit.
        let commit_seq = w.commit_seq();
        if let Some(xid) = self.xid {
            engine.reserve_logical_commit(xid.0, commit_seq);
        }
        self.session.update_activity(|a| a.xid_commit_seq = Some(commit_seq));
        let seq = match w.commit() {
            Ok(s) => s,
            Err(e) => {
                if let Some(xid) = self.xid {
                    engine.unreserve_logical_commit(xid.0);
                }
                self.abandon_commit();
                return Err(e);
            }
        };

        // 5. Durable: clear flushed pending ceilings and invalidate cached sequence state before
        //    releasing locks.
        if let Some(mut guard) = entries.take() {
            if !pending.is_empty() {
                engine.sequences().clear_pending(&mut guard, &self.branch, self.database, &pending);
            }
            if copies {
                SequenceStore::forget_entries(&mut guard, &self.branch);
            }
            for relid in seq_relids {
                guard.remove(&SeqCacheKey { branch: self.branch, database: self.database, relid });
            }
        } else if !seq_relids.is_empty() {
            engine.sequences().invalidate_keys(&self.branch, self.database, &seq_relids);
        }
        self.finish_committed(Some(seq), &slot_counters).map(|outcome| (outcome, merged))
    }
}

/// Steps 4a-4d inside an open storage write, moving the overlay parts out without cloning.
fn flush_and_apply_owned(
    txn: &mut Txn,
    seqs: Option<&mut SeqEntries>,
    pending: &[(RelId, sequence::SequenceState)],
    w: &mut WriteTxn<'_>,
) -> Result<()> {
    if let Some(seqs) = seqs {
        let ctx = OpCtx { commit_seq: w.commit_seq(), now_unix_ms: now_unix_ms() };
        SequenceStore::flush_branch(seqs, w, &ctx, &txn.branch)?;
    }
    let (map, range_deletes, sorted_runs) = txn.overlay.take_committed_parts();
    apply_parts_with_pending(txn, map, range_deletes, sorted_runs, pending, w).map(|_| ())
}

pub(crate) fn apply_commit_with_pending(
    txn: &Txn,
    pending: &[(RelId, sequence::SequenceState)],
    w: &mut WriteTxn<'_>,
) -> Result<pgarbor_common::PageId> {
    let (map, range_deletes, sorted_runs) = txn.overlay.committed_parts();
    apply_parts_with_pending(txn, map, range_deletes, sorted_runs, pending, w)
}

fn split_shared_and_local(
    db: Oid,
    map: BTreeMap<Vec<u8>, Option<Vec<u8>>>,
) -> (BTreeMap<Vec<u8>, Option<Vec<u8>>>, BTreeMap<Vec<u8>, Option<Vec<u8>>>) {
    if db == SHARED_DATABASE_OID || !map.keys().any(|k| is_shared_key(k)) {
        return (BTreeMap::new(), map);
    }
    map.into_iter().partition(|(k, _)| is_shared_key(k))
}

fn apply_parts_with_pending(
    txn: &Txn,
    map: BTreeMap<Vec<u8>, Option<Vec<u8>>>,
    range_deletes: Vec<(Vec<u8>, Vec<u8>)>,
    sorted_runs: Vec<SortedRun>,
    pending: &[(RelId, sequence::SequenceState)],
    w: &mut WriteTxn<'_>,
) -> Result<pgarbor_common::PageId> {
    let dir = w.directory_root();
    let branch = txn.branch;
    let db: Oid = txn.database;
    let loaded = directory::load_record(&w.tree(dir), &branch)?;
    let rec = match loaded {
        Some(r) => r,
        None => return Err(pgarbor_branches::error::branch_id_not_found(&branch)),
    };
    if rec.state == BranchState::Deleted || rec.generation != txn.generation {
        return Err(error::branch_changed_under_transaction(&txn.branch_name));
    }
    let root_of = |database: Oid| {
        rec.database_root(database).ok_or_else(|| error::database_not_in_branch(database, &txn.branch_name))
    };
    let old_root = root_of(db)?;
    // Shared rows go to their own tree; both roots move in this one storage transaction.
    // A session of the shared database keeps every key in that one tree.
    let (mut shared, mut local) = split_shared_and_local(db, map);
    for write in &txn.guarded {
        // As for the other writes: each key is read and written in the tree that has it.
        let in_shared = |key: &[u8]| db != SHARED_DATABASE_OID && is_shared_key(key);
        let mut holds = true;
        for (i, key) in write.unchanged.iter().enumerate() {
            // A prepared transaction has kept what its snapshot showed; it has no snapshot any more.
            let before = match (&write.base, &txn.snapshot) {
                (Some(base), _) => base.get(i).cloned().flatten(),
                (None, Some(snapshot)) => snapshot.base_get(key)?,
                (None, None) => {
                    holds = false;
                    break;
                }
            };
            let root = if in_shared(key) { root_of(SHARED_DATABASE_OID)? } else { old_root };
            holds = holds && w.tree(root).get(key)? == before;
        }
        if holds {
            let tree = if in_shared(&write.key) { &mut shared } else { &mut local };
            tree.insert(write.key.clone(), write.value.clone());
        }
    }
    let shared = (!shared.is_empty()).then(|| WriteBatch::from_map(shared));
    // Readers find changed statistics by their stamp; the commit number is one no other writer has.
    local.remove(OWN_STATS_STAMP_KEY.as_slice());
    if local.keys().any(|key| pgarbor_common::stats_keys::is_stats_row_key(key)) {
        let stamp = w.commit_seq().0.to_be_bytes().to_vec();
        local.insert(pgarbor_common::stats_keys::stats_stamp_key(), Some(stamp));
    }
    for &(relid, st) in pending {
        let key = sequence::seq_key(relid);
        if !local.contains_key(key.as_slice()) && w.get(old_root, &key)?.is_some() {
            local.insert(key.to_vec(), Some(st.encode()?));
        }
    }
    let local = WriteBatch::from_parts(local, range_deletes, sorted_runs);
    w.require_feature(txn.features);
    let new_root = w.apply(old_root, &local)?;
    let mut changed = Vec::with_capacity(2);
    if new_root != old_root {
        changed.push((db, new_root));
    }
    if let Some(batch) = shared {
        let old_shared = root_of(SHARED_DATABASE_OID)?;
        changed.push((SHARED_DATABASE_OID, w.apply(old_shared, &batch)?));
    }
    if changed.is_empty() {
        changed.push((db, new_root));
    }
    let mut created = Vec::new();
    let mut dropped = Vec::new();
    for op in &txn.database_ops {
        match op {
            DatabaseOp::Create { oid, source } => {
                let root = match source {
                    DatabaseSource::Copy(template) => root_of(*template)?,
                    DatabaseSource::Fresh(batch) => w.apply(pgarbor_common::PageId::NONE, batch)?,
                };
                created.push((*oid, root));
            }
            DatabaseOp::Drop { oid } => dropped.push(*oid),
        }
    }
    let ctx = OpCtx { commit_seq: w.commit_seq(), now_unix_ms: now_unix_ms() };
    let new_dir = {
        let mut t = w.tree(dir);
        for (database, root) in changed {
            ops::advance_head(&mut t, &ctx, &branch, txn.generation, database, root)?;
        }
        for (oid, root) in created {
            ops::add_database(&mut t, &branch, oid, root)?;
        }
        for oid in dropped {
            ops::remove_database(&mut t, &branch, oid)?;
        }
        directory::store_next_xid(&mut t, txn.engine.peek_next_txn_id())?;
        txn.engine.store_attribute_version(&mut t)?;
        // In the same storage transaction as its writes: they are applied exactly once.
        if let Some(gid) = &txn.prepared_gid {
            directory::remove_prepared(&mut t, gid)?;
        }
        t.root()
    };
    w.set_directory_root(new_dir);
    Ok(new_root)
}

pub fn describe_commit(seq: Option<CommitSeq>) -> String {
    match seq {
        Some(s) => format!("committed at {}", s.0),
        None => "committed (no changes)".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn describe() {
        assert_eq!(describe_commit(None), "committed (no changes)");
        assert_eq!(describe_commit(Some(CommitSeq(7))), "committed at 7");
    }

    #[test]
    fn sequence_keys_extracted() {
        let mut k = SpaceId::SEQUENCES.prefix().to_vec();
        k.extend_from_slice(&16400u32.to_be_bytes());
        let other = vec![0u8, 0, 0, 1, 0, 0, 0, 9];
        let short = vec![0u8, 0, 0, 2];
        let keys = [k, other, short];
        assert_eq!(sequence_relids(keys.iter()), vec![16400]);
    }

    #[test]
    fn own_stats_stamp_key_matches_common_and_split_skips_partition() {
        assert_eq!(
            OWN_STATS_STAMP_KEY.as_slice(),
            pgarbor_common::stats_keys::own_stats_stamp_key().as_slice()
        );
        let mut local_only = BTreeMap::new();
        local_only.insert(b"local".to_vec(), Some(b"1".to_vec()));
        let (shared, local) = split_shared_and_local(5, local_only);
        assert!(shared.is_empty());
        assert_eq!(local.len(), 1);
    }

    #[test]
    fn logical_commit_reservation_prevents_out_of_order_wedge_and_loss() {
        use crate::engine::Engine;
        use crate::logical_changes::{LogicalChangeKind::Message, OriginFilter::Any};
        use crate::options::{EngineOptions, SessionRequest};
        use pgarbor_branches::BranchRef;
        use pgarbor_storage::MemVfs;
        use std::path::Path;

        let opts = EngineOptions { vfs: Some(Arc::new(MemVfs::new())), ..EngineOptions::default() };
        let e = Engine::create(Path::new("/logical-ooo.pga"), &opts).unwrap();
        let main = e.branches().get(&BranchRef::name("main")).unwrap();
        let s = e.attach_session(&SessionRequest::embedded("main")).unwrap();
        let mut sopts = crate::logical_slots::CreateSlotOptions::new("ooo", "pgoutput");
        (sopts.temporary, sopts.export_snapshot) = (true, false);
        e.logical_slots().create_slot_with_snapshot(&e, &s, &sopts, e.logical_change_log(), Some(std::time::Duration::from_secs(1))).unwrap();

        let (xid_a, xid_b) = (100u64, 101u64);
        let (seq_a, seq_b) = (CommitSeq(10), CommitSeq(11));
        e.record_logical_change(s.id(), main.id, 5, xid_a, None, Message { transactional: true, prefix: "a".into(), content: b"first".to_vec() });
        e.record_logical_change(s.id(), main.id, 5, xid_b, None, Message { transactional: true, prefix: "b".into(), content: b"second".to_vec() });

        // Both reserve under the writer lock before releasing it.
        e.reserve_logical_commit(xid_a, seq_a);
        e.reserve_logical_commit(xid_b, seq_b);

        // Txn B (seq 11) completes durability registration and flushes BEFORE Txn A (seq 10).
        e.record_logical_committed(xid_b, seq_b);
        e.flush_logical_committed_checked().unwrap();
        assert!(e.logical_change_log().commits_since(main.id, 5, 0, Any).is_empty(), "seq 11 must wait for in-flight seq 10");

        // Txn A completes; next flush appends both in strict order (10 then 11) with no wedge or loss.
        e.record_logical_committed(xid_a, seq_a);
        e.flush_logical_committed_checked().unwrap();
        let commits = e.logical_change_log().commits_since(main.id, 5, 0, Any);
        let seqs: Vec<u64> = commits.iter().map(|r| r.commit_seq.0).collect();
        assert_eq!(seqs, vec![10, 11]);
    }

    #[test]
    fn twophase_resolved_logical_outcome_handles_rollback_and_no_double_record() {
        use crate::engine::Engine;
        use crate::logical_changes::{LogicalChangeKind::Message, OriginFilter::Any};
        use crate::options::{EngineOptions, SessionRequest};
        use crate::types::TxnOptions;
        use pgarbor_branches::BranchRef;
        use pgarbor_common::KvWrite;
        use pgarbor_storage::MemVfs;
        use std::path::Path;

        let opts = EngineOptions { vfs: Some(Arc::new(MemVfs::new())), ..EngineOptions::default() };
        let e = Engine::create(Path::new("/twophase-logical.pga"), &opts).unwrap();
        let main = e.branches().get(&BranchRef::name("main")).unwrap();
        let s = e.attach_session(&SessionRequest::embedded("main")).unwrap();
        let mut sopts = crate::logical_slots::CreateSlotOptions::new("tp", "pgoutput");
        (sopts.temporary, sopts.two_phase, sopts.export_snapshot) = (true, true, false);
        e.logical_slots().create_slot_with_snapshot(&e, &s, &sopts, e.logical_change_log(), Some(std::time::Duration::from_secs(1))).unwrap();

        // RolledBack outcome from resolve must discard logical changes, never mark committed.
        let xid_rb = 500u64;
        e.record_logical_change(s.id(), main.id, 5, xid_rb, None, Message { transactional: true, prefix: "rb".into(), content: b"no".to_vec() });
        e.record_resolved_logical(xid_rb, &Ok(CommitOutcome::RolledBack));
        e.flush_logical_committed_checked().unwrap();
        assert!(e.logical_change_log().commits_since(main.id, 5, 0, Any).is_empty());

        // Committed outcome from resolve must NOT call record_logical_committed a second time.
        let xid_cm = 501u64;
        e.record_logical_change(s.id(), main.id, 5, xid_cm, None, Message { transactional: true, prefix: "cm".into(), content: b"ok".to_vec() });
        e.record_resolved_logical(xid_cm, &Ok(CommitOutcome::Committed { seq: Some(CommitSeq(7)) }));
        e.flush_logical_committed_checked().unwrap();
        assert!(e.logical_change_log().commits_since(main.id, 5, 0, Any).is_empty());

        // Real COMMIT PREPARED records exactly once (inside txn.commit()) and flushes cleanly.
        let mut txn = e.begin(&s, &TxnOptions::default()).unwrap();
        txn.begin_statement().unwrap();
        txn.kv("INSERT").put(b"k", b"v").unwrap();
        let xid = txn.request_xid().0;
        e.record_logical_change(s.id(), main.id, 5, xid, None, Message { transactional: true, prefix: "ok".into(), content: b"yes".to_vec() });
        txn.prepare_two_phase("g_ok", 10, 4).unwrap();
        e.finish_prepared("g_ok", true).unwrap();
        e.flush_logical_committed_checked().unwrap();
        assert_eq!(e.logical_change_log().commits_since(main.id, 5, 0, Any).len(), 1);
    }
}
