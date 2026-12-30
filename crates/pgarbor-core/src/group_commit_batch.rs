//! Batch orchestration, pending sequence ceiling flush, commit finalization, and single-member
//! fast path for group commit.
use super::apply::{
    apply_coalesced_groups, apply_plain_same_scope, apply_remaining_members,
    scan_all_plain_same_scope,
};
use super::{
    CommitRequest, CommitResult, GroupCommitCounters, HashMapScope, MAX_COALESCED_KEY_LEN,
    OWN_STATS_STAMP_KEY,
};
use crate::commit;
use crate::engine::Engine;
use crate::error;
use crate::sequence::store::{SeqCacheKey, SeqEntries};
use crate::sequence::{self, SequenceState, SequenceStore};
use crate::types::CommitOutcome;
use pgarbor_branches::{directory, ops, OpCtx};
use pgarbor_common::{BranchId, CommitSeq, Oid, PgError, RelId, Result};
use pgarbor_storage::{WriteBatch, WriteTxn};
use std::collections::{BTreeMap, HashSet};
use std::sync::MutexGuard;

pub(super) struct BatchState {
    pub(super) commit_seq: CommitSeq,
    pub(super) outcomes: Vec<Option<Result<CommitOutcome>>>,
    pub(super) saved_slots: Vec<Vec<(RelId, u64)>>,
    pub(super) written_seq_keys: HashSet<(BranchId, Oid, RelId)>,
    pub(super) touched_scopes: HashMapScope,
    pub(super) only_pending_indices: BTreeMap<(BranchId, Oid), Vec<usize>>,
    pub(super) wrote_any: bool,
}

type ScopePending = (BranchId, Oid, Vec<(RelId, SequenceState)>);
type PendingByScope = BTreeMap<(BranchId, Oid), Vec<(RelId, SequenceState)>>;

/// Strict lock order: `SequenceStore.entries` BEFORE `container.begin_write()`.
/// If no scope has pending ceilings, drop the guard immediately before taking the writer so
/// concurrent `nextval()` calls never block behind this batch's fsync.
fn collect_pending_by_scope<'a>(
    engine: &'a Engine,
    batch: &[CommitRequest],
) -> (Option<MutexGuard<'a, SeqEntries>>, PendingByScope) {
    let mut scopes: Vec<(BranchId, Oid)> = Vec::with_capacity(batch.len());
    for item in batch {
        let scope = (item.txn.branch, item.txn.database);
        if !scopes.contains(&scope) {
            scopes.push(scope);
        }
    }
    let mut pending_by_scope: PendingByScope = BTreeMap::new();
    let mut entries = if engine.sequences().has_any_pending() {
        Some(engine.sequences().lock_entries())
    } else {
        None
    };
    if let Some(guard) = entries.as_ref() {
        for &(branch, db) in &scopes {
            let pending = SequenceStore::pending_for(guard, &branch, db, &[]);
            if !pending.is_empty() {
                pending_by_scope.insert((branch, db), pending);
            }
        }
        if pending_by_scope.is_empty() {
            engine.sequences().refresh_has_any_pending(guard);
        }
    }
    if pending_by_scope.is_empty() {
        entries = None;
    }
    (entries, pending_by_scope)
}

/// Execute a batch of 1 or more commit requests inside a single `WriteTxn`.
///
/// Mirrors PostgreSQL `XLogFlush` batching: one write transaction, one `sync_data`, one superblock
/// slot write, and one `sync_data` make every non-failing member durable together.
pub(super) fn execute_batch(
    engine: &Engine,
    counters: &GroupCommitCounters,
    mut batch: Vec<CommitRequest>,
) -> Vec<CommitResult> {
    let len = batch.len();
    if len == 1
        && !engine.sequences().has_any_pending()
        && !batch[0].only_pending
        && batch[0].txn.guarded.is_empty()
        && batch[0].txn.database_ops.is_empty()
        && batch[0].txn.prepared_gid.is_none()
        && batch[0].txn.overlay.range_deletes().is_empty()
        && batch[0].txn.overlay.sorted_runs().is_empty()
        && !batch[0].txn.overlay.is_empty()
        && batch[0]
            .txn
            .overlay
            .as_map()
            .keys()
            .all(|k| k.len() <= MAX_COALESCED_KEY_LEN)
        && let Some(req) = batch.pop()
    {
        return vec![execute_single_plain_no_pending(engine, counters, req)];
    }

    let (entries, pending_by_scope) = collect_pending_by_scope(engine, &batch);

    let mut w = match engine.container().begin_write() {
        Ok(w) => w,
        Err(e) => {
            drop(entries);
            return batch
                .into_iter()
                .map(|req| CommitResult { txn: req.txn, saved_slots: Vec::new(), outcome: Err(e.clone()) })
                .collect();
        }
    };

    let mut state = BatchState {
        commit_seq: w.commit_seq(),
        outcomes: vec![None; len],
        saved_slots: vec![Vec::new(); len],
        written_seq_keys: HashSet::new(),
        touched_scopes: BTreeMap::new(),
        only_pending_indices: BTreeMap::new(),
        wrote_any: false,
    };

    let scan = scan_all_plain_same_scope(&batch);

    let mut handled = vec![false; len];
    if scan.all_plain_same_scope {
        handled.fill(true);
        apply_plain_same_scope(engine, counters, &mut batch, &mut w, &mut state, &scan);
    } else if len >= 2 {
        apply_coalesced_groups(counters, &mut batch, &mut w, &mut state, &mut handled);
    }

    apply_remaining_members(engine, counters, &mut batch, &mut w, &mut state, &handled);

    let flushed_pending =
        flush_pending_sequence_ceilings(counters, &batch, &mut w, &mut state, pending_by_scope);

    finalize_batch_write(engine, counters, &batch, w, &mut state, entries, &flushed_pending);

    batch
        .into_iter()
        .zip(state.saved_slots)
        .zip(state.outcomes)
        .map(|((req, saved), outcome)| CommitResult {
            txn: req.txn,
            saved_slots: saved,
            outcome: outcome.unwrap_or_else(|| Err(PgError::internal("missing group commit outcome"))),
        })
        .collect()
}

/// Flush pending sequence ceilings for touched or explicitly requested scopes, excluding keys
/// written by succeeded members in this batch so RESTART/DROP are never overwritten.
fn flush_pending_sequence_ceilings(
    counters: &GroupCommitCounters,
    batch: &[CommitRequest],
    w: &mut WriteTxn<'_>,
    state: &mut BatchState,
    pending_by_scope: PendingByScope,
) -> Vec<ScopePending> {
    let commit_seq = state.commit_seq;
    let mut flushed_pending: Vec<ScopePending> = Vec::new();
    for ((branch, db), raw_pending) in pending_by_scope {
        let op_indices = state.only_pending_indices.remove(&(branch, db)).unwrap_or_default();
        let touched_gen = state.touched_scopes.get(&(branch, db)).copied();
        let filtered: Vec<(RelId, SequenceState)> = raw_pending
            .into_iter()
            .filter(|(relid, _)| !state.written_seq_keys.contains(&(branch, db, *relid)))
            .collect();

        if filtered.is_empty() {
            for idx in op_indices {
                match touched_gen {
                    Some(expected_gen) if batch[idx].txn.generation != expected_gen => {
                        state.outcomes[idx] = Some(Err(error::branch_changed_under_transaction(&batch[idx].txn.branch_name)));
                        counters.record_isolated_error();
                    }
                    Some(_) => {}
                    None => state.outcomes[idx] = Some(Ok(CommitOutcome::Committed { seq: None })),
                }
            }
            continue;
        }
        if touched_gen.is_none() && op_indices.is_empty() {
            continue;
        }

        let dir = w.directory_root();
        let rec = match directory::load_record(&w.tree(dir), &branch) {
            Ok(Some(rec)) => rec,
            Ok(None) => {
                let err = pgarbor_branches::error::branch_id_not_found(&branch);
                for idx in op_indices {
                    state.outcomes[idx] = Some(Err(err.clone()));
                    counters.record_isolated_error();
                }
                continue;
            }
            Err(e) => {
                for idx in op_indices {
                    state.outcomes[idx] = Some(Err(e.clone()));
                    counters.record_isolated_error();
                }
                continue;
            }
        };

        for &idx in &op_indices {
            if !rec.is_active() || rec.generation != batch[idx].txn.generation {
                state.outcomes[idx] = Some(Err(error::branch_changed_under_transaction(&batch[idx].txn.branch_name)));
                counters.record_isolated_error();
            } else if rec.database_root(db).is_none() {
                state.outcomes[idx] = Some(Err(error::database_not_in_branch(db, &batch[idx].txn.branch_name)));
                counters.record_isolated_error();
            }
        }
        let any_op_live = op_indices.iter().any(|&idx| state.outcomes[idx].is_none());
        if touched_gen.is_none() && !any_op_live {
            continue;
        }

        let cp = w.checkpoint();
        let flush_res = (|| -> Result<bool> {
            let root = rec
                .database_root(db)
                .ok_or_else(|| error::database_not_in_branch(db, &rec.name))?;
            let mut pbatch = WriteBatch::new();
            for &(relid, st) in &filtered {
                let key = sequence::seq_key(relid);
                if w.get(root, &key)?.is_some() {
                    pbatch.put(&key, &st.encode()?);
                }
            }
            if pbatch.is_empty() {
                return Ok(false);
            }
            let new_root = w.apply(root, &pbatch)?;
            let ctx = OpCtx { commit_seq, now_unix_ms: commit::now_unix_ms() };
            let new_dir = {
                let mut t = w.tree(dir);
                ops::advance_head(&mut t, &ctx, &branch, rec.generation, db, new_root)?;
                t.root()
            };
            w.set_directory_root(new_dir);
            Ok(true)
        })();
        match flush_res {
            Ok(true) => {
                w.freeze_private();
                state.wrote_any = true;
                flushed_pending.push((branch, db, filtered));
            }
            Ok(false) => {
                w.rollback_to(cp);
                flushed_pending.push((branch, db, filtered));
                if touched_gen.is_none() {
                    for idx in op_indices {
                        if state.outcomes[idx].is_none() {
                            state.outcomes[idx] = Some(Ok(CommitOutcome::Committed { seq: None }));
                        }
                    }
                }
            }
            Err(e) => {
                w.rollback_to(cp);
                // Fail every batch member in this (branch, db) scope still pending an outcome:
                // normal writers in the same scope must not commit without durable sequence ceilings.
                for (idx, item) in batch.iter().enumerate() {
                    if item.txn.branch == branch && item.txn.database == db && state.outcomes[idx].is_none() {
                        state.outcomes[idx] = Some(Err(e.clone()));
                        counters.record_isolated_error();
                    }
                }
            }
        }
    }

    // Any remaining `only_pending` scopes had no pending ceilings left when `entries` was locked.
    for ((branch, db), op_indices) in std::mem::take(&mut state.only_pending_indices) {
        let touched_gen = state.touched_scopes.get(&(branch, db)).copied();
        for idx in op_indices {
            match touched_gen {
                Some(expected_gen) if batch[idx].txn.generation != expected_gen => {
                    state.outcomes[idx] = Some(Err(error::branch_changed_under_transaction(&batch[idx].txn.branch_name)));
                    counters.record_isolated_error();
                }
                Some(_) => {}
                None => state.outcomes[idx] = Some(Ok(CommitOutcome::Committed { seq: None })),
            }
        }
    }

    flushed_pending
}

/// Abort an empty write transaction or commit (deferred or syncing), updating `SequenceStore`
/// while still holding `entries` before any member wakes and releases its locks.
fn finalize_batch_write(
    engine: &Engine,
    counters: &GroupCommitCounters,
    batch: &[CommitRequest],
    w: WriteTxn<'_>,
    state: &mut BatchState,
    mut entries: Option<MutexGuard<'_, SeqEntries>>,
    flushed_pending: &[ScopePending],
) {
    if !state.wrote_any {
        w.abort();
        drop(entries);
    } else {
        // Defer superblock/fsync only when the container is syncing AND every live writing member
        // allows `synchronous_commit = off` (never defer pure sequence-ceiling flushes or any batch
        // containing a syncing member, which flushes all prior deferred commits in one barrier).
        let mut reserve = commit::LogicalReserveGuard::new(engine);
        let mut live_writers = 0usize;
        let mut all_deferred = engine.container().is_syncing();
        for (i, item) in batch.iter().enumerate() {
            if state.outcomes[i].is_none() {
                if let Some(xid) = item.txn.xid { reserve.reserve(xid.0, state.commit_seq); }
                if !item.only_pending {
                    live_writers += 1;
                    if item.txn.synchronous_commit().requires_sync_on_commit() { all_deferred = false; }
                }
            }
        }
        let commit_res = if all_deferred && live_writers > 0 { w.commit_deferred() } else { w.commit() };
        match commit_res {
            Ok(seq) => {
                reserve.disarm();
                // Clear flushed pending ceilings and invalidate written sequence keys while still
                // holding `entries`, before any member wakes and releases its locks.
                if let Some(mut guard) = entries.take() {
                    for (branch, db, flushed) in flushed_pending {
                        engine.sequences().clear_pending(&mut guard, branch, *db, flushed);
                    }
                    for (i, item) in batch.iter().enumerate() {
                        if state.outcomes[i].is_none() && !item.only_pending {
                            for &relid in &item.seq_relids {
                                guard.remove(&SeqCacheKey { branch: item.txn.branch, database: item.txn.database, relid });
                            }
                        }
                    }
                    engine.sequences().refresh_has_any_pending(&guard);
                    drop(guard);
                } else {
                    for (i, item) in batch.iter().enumerate() {
                        if state.outcomes[i].is_none() && !item.only_pending && !item.seq_relids.is_empty() {
                            engine.sequences().invalidate_keys(&item.txn.branch, item.txn.database, &item.seq_relids);
                        }
                    }
                }
                let mut committed_count = 0usize;
                for slot in &mut state.outcomes {
                    if slot.is_none() {
                        *slot = Some(Ok(CommitOutcome::Committed { seq: Some(seq) }));
                        committed_count += 1;
                    }
                }
                counters.record_batch(batch.len(), committed_count);
            }
            Err(e) => {
                drop(reserve);
                drop(entries);
                for slot in &mut state.outcomes { if slot.is_none() { *slot = Some(Err(e.clone())); } }
            }
        }
    }
}

/// Zero-overhead fast path for a single plain overlay commit when no sequences have pending
/// persist ceilings. Avoids allocating `outcomes`, `saved_slots`, `scopes`, `handled`,
/// `written_seq_keys`, `touched_scopes`, and `only_pending_indices`.
fn execute_single_plain_no_pending(
    engine: &Engine,
    counters: &GroupCommitCounters,
    mut req: CommitRequest,
) -> CommitResult {
    let mut w = match engine.container().begin_write() {
        Ok(w) => w,
        Err(e) => {
            return CommitResult { txn: req.txn, saved_slots: Vec::new(), outcome: Err(e) };
        }
    };
    let commit_seq = w.commit_seq();
    let branch = req.txn.branch;
    let db = req.txn.database;
    let ok_gen = req.txn.generation;
    let features = req.txn.features;
    let dir = w.directory_root();
    let rec_res = directory::load_record(&w.tree(dir), &branch);
    let applied = match rec_res {
        Ok(Some(rec)) if rec.is_active() && rec.generation == ok_gen => {
            let old_root = rec.database_root(db);
            let mut has_shared = false;
            let mut has_stats_row = false;
            let mut has_own_stats = false;
            for k in req.txn.overlay.as_map().keys() {
                if db != crate::shared_keys::SHARED_DATABASE_OID
                    && !has_shared
                    && !req.txn.overlay.is_private(k)
                    && crate::shared_keys::is_shared_key(k)
                {
                    has_shared = true;
                }
                if !has_stats_row && pgarbor_common::stats_keys::is_stats_row_key(k) {
                    has_stats_row = true;
                }
                if !has_own_stats && k.as_slice() == OWN_STATS_STAMP_KEY.as_slice() {
                    has_own_stats = true;
                }
            }
            let shared_root = if has_shared {
                rec.database_root(crate::shared_keys::SHARED_DATABASE_OID)
            } else {
                None
            };
            if old_root.is_none() {
                Err(error::database_not_in_branch(db, &req.txn.branch_name))
            } else if has_shared && shared_root.is_none() {
                Err(error::database_not_in_branch(crate::shared_keys::SHARED_DATABASE_OID, &rec.name))
            } else {
                let old_root = old_root.unwrap_or(pgarbor_common::PageId::NONE);
                req.txn.save_slot_counters().and_then(|saved| {
                    let (mut local, _, _) = req.txn.overlay.take_committed_parts();
                    let mut shared = BTreeMap::new();
                    if has_shared {
                        let (s, l): (BTreeMap<_, _>, BTreeMap<_, _>) =
                            local.into_iter().partition(|(k, _)| crate::shared_keys::is_shared_key(k));
                        shared = s;
                        local = l;
                    }
                    if has_own_stats {
                        local.remove(OWN_STATS_STAMP_KEY.as_slice());
                    }
                    if has_stats_row {
                        let stamp = commit_seq.0.to_be_bytes().to_vec();
                        local.insert(pgarbor_common::stats_keys::stats_stamp_key(), Some(stamp));
                    }
                    w.require_feature(features);
                    let new_root = w.apply(old_root, &WriteBatch::from_map(local))?;
                    let mut changed = Vec::with_capacity(2);
                    if new_root != old_root || shared_root.is_none() {
                        changed.push((db, new_root));
                    }
                    if let Some(old_shared) = shared_root
                        && !shared.is_empty()
                    {
                        let new_shared = w.apply(old_shared, &WriteBatch::from_map(shared))?;
                        changed.push((crate::shared_keys::SHARED_DATABASE_OID, new_shared));
                    }
                    let ctx = OpCtx { commit_seq, now_unix_ms: commit::now_unix_ms() };
                    let new_dir = {
                        let mut t = w.tree(dir);
                        for (database, root) in changed {
                            ops::advance_head(&mut t, &ctx, &branch, ok_gen, database, root)?;
                        }
                        directory::store_next_xid(&mut t, engine.peek_next_txn_id())?;
                        engine.store_attribute_version(&mut t)?;
                        t.root()
                    };
                    w.set_directory_root(new_dir);
                    Ok(saved)
                })
            }
        }
        Ok(Some(_)) => Err(error::branch_changed_under_transaction(&req.txn.branch_name)),
        Ok(None) => Err(pgarbor_branches::error::branch_id_not_found(&branch)),
        Err(e) => Err(e),
    };
    let saved = match applied {
        Ok(saved) => saved,
        Err(e) => {
            w.abort();
            counters.record_isolated_error();
            return CommitResult { txn: req.txn, saved_slots: Vec::new(), outcome: Err(e) };
        }
    };
    let mut reserve = commit::LogicalReserveGuard::new(engine);
    if let Some(xid) = req.txn.xid { reserve.reserve(xid.0, commit_seq); }
    let defer = engine.container().is_syncing() && !req.txn.synchronous_commit().requires_sync_on_commit();
    let commit_res = if defer { w.commit_deferred() } else { w.commit() };
    match commit_res {
        Ok(seq) => {
            reserve.disarm();
            req.txn.session.update_activity(|a| a.xid_commit_seq = Some(commit_seq));
            if !req.seq_relids.is_empty() { engine.sequences().invalidate_keys(&branch, db, &req.seq_relids); }
            counters.record_batch(1, 1);
            CommitResult { txn: req.txn, saved_slots: saved, outcome: Ok(CommitOutcome::Committed { seq: Some(seq) }) }
        }
        Err(e) => { drop(reserve); CommitResult { txn: req.txn, saved_slots: saved, outcome: Err(e) } }
    }
}
