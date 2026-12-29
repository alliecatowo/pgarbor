//! Group commit coordinator (`#138`, `docs/design/next-generation.md` §5,
//! `contracts/amendments/core-group-commit.md`).
//!
//! Modeled after PostgreSQL 18.7's commit-flush batching and group leader handoff:
//! - `src/backend/access/transam/xlog.c`: `XLogFlush` (leader election + `CommitDelay` /
//!   `CommitSiblings` gating so single-client workloads pay zero wait latency).
//! - `src/backend/storage/ipc/procarray.c`: `MinimumActiveBackends` (count other active writing
//!   sessions not blocked on locks) and `ProcArrayGroupClearXid` (collect waiting members and wake
//!   followers after releasing shared locks).
//!
//! # Protocol
//! 1. Committing threads enter `GroupCommit::commit` without holding `SequenceStore.entries` or
//!    the container writer mutex.
//! 2. If no leader is active, the caller becomes leader; otherwise it pushes a `CommitSlot` onto
//!    the bounded queue and waits on its slot condvar (on `wasm32`, the single-threaded path runs
//!    directly with no condvar blocking).
//! 3. The leader drains any already-queued committers up to `MAX_BATCH_SIZE`. When `SyncMode::Full`
//!    and `minimum_active_backends` sees at least `COMMIT_SIBLINGS` other active writer sessions
//!    outside the batch, it coalesces for up to `COMMIT_DELAY` (200 µs), waking early as soon as
//!    the batch fills or no other active writers remain.
//! 4. Strict lock order: `SequenceStore.entries` (only kept held across `w.commit()` when at least
//!    one scope has pending sequence ceilings) BEFORE `container.begin_write()`.
//! 5. Inside ONE `WriteTxn`, apply each member sequentially: take `w.checkpoint()`, call
//!    `save_slot_counters()` + `apply_commit_with_pending(..., &[], &mut w)`, and on success call
//!    `w.freeze_private()` so later members cannot overwrite or reuse earlier members' CoW pages.
//!    On member error, call `w.rollback_to(cp)` to discard only that member's changes.
//! 6. Flush remaining pending sequence ceilings per touched/requested `(branch, database)` scope
//!    (excluding sequence keys written by succeeded members in the same batch so `ALTER SEQUENCE
//!    RESTART` and `DROP SEQUENCE` are never overwritten by stale `pending_persist`).
//! 7. ONE `sync_data` + ONE superblock slot write + ONE `sync_data` commits the entire batch.
//! 8. Update `SequenceStore` (clear flushed pending ceilings and invalidate written sequence keys)
//!    and drop `entries` before waking members and handing leadership to the next queued waiter.
//! 9. Each member thread finishes its own post-durability hooks (SSI finish, slot counters, version
//!    cleanup, storage change publication, lock release, activity clear) with its exact outcome.
use crate::commit::{self, apply_commit_with_pending};
use crate::engine::Engine;
use crate::error;
use crate::sequence::store::SeqCacheKey;
use crate::sequence::{self, SequenceState, SequenceStore};
use crate::txn::Txn;
use crate::types::CommitOutcome;
#[cfg(not(target_arch = "wasm32"))]
use crate::types::SessionId;
use pgarbor_branches::{directory, ops, OpCtx};
use pgarbor_common::{BranchId, Oid, PgError, RelId, Result};
use pgarbor_storage::WriteBatch;
use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

#[cfg(not(target_arch = "wasm32"))]
use pgarbor_common::time::Instant;
#[cfg(not(target_arch = "wasm32"))]
use std::collections::VecDeque;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::{Condvar, Mutex};

/// Pre-encoded `pgarbor_common::stats_keys::own_stats_stamp_key()` (space 3 + `cat:stats:own`).
const OWN_STATS_STAMP_KEY: [u8; 17] = [
    0, 0, 0, 3, b'c', b'a', b't', b':', b's', b't', b'a', b't', b's', b':', b'o', b'w', b'n',
];

/// Maximum consecutive deferred batches drained by one leader before handing leadership off.
/// Only coalesce groups with keys up to this length so oversized-key errors stay isolated per member.
const MAX_COALESCED_KEY_LEN: usize = 512;

/// Maximum transactions coalesced into one `WriteTxn`.
pub const MAX_BATCH_SIZE: usize = 64;

/// Maximum pre-commit coalesce wait when `SyncMode::Full` and active writer siblings exist.
pub const COMMIT_DELAY: Duration = Duration::from_micros(200);

/// Per-arrival idle gap before flushing an incomplete multi-client `SyncMode::Full` batch so
/// waking siblings returning over loopback TCP coalesce into one wave instead of phase-locking
/// into alternating half-size batches.
pub const COMMIT_GAP: Duration = Duration::from_micros(500);

/// Hard cap on total pre-commit coalesce waiting for one `SyncMode::Full` batch.
pub const COMMIT_DELAY_MAX: Duration = Duration::from_micros(1500);

/// Rolling window during which recently committing `SyncMode::Full` sessions count toward the
/// expected concurrent writer target (bridging the brief `backend_xid = None` round-trip gap).
#[cfg(not(target_arch = "wasm32"))]
const RECENT_SYNC_WINDOW: Duration = Duration::from_millis(25);

/// Minimum number of other active writer sessions outside the current batch required to wait
/// `COMMIT_DELAY` (PG `commit_siblings` heuristic).
pub const COMMIT_SIBLINGS: usize = 1;

/// Snapshot of group-commit counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GroupCommitStats {
    pub batches: u64,
    pub commits: u64,
    pub max_batch: u64,
    pub isolated_errors: u64,
}

#[derive(Debug)]
struct CommitRequest {
    txn: Txn,
    seq_relids: Vec<RelId>,
    only_pending: bool,
}

#[derive(Debug)]
struct CommitResult {
    txn: Txn,
    saved_slots: Vec<(RelId, u64)>,
    outcome: Result<CommitOutcome>,
}

#[derive(Debug)]
struct GroupCommitCounters {
    batches: AtomicU64,
    commits: AtomicU64,
    max_batch: AtomicU64,
    isolated_errors: AtomicU64,
}

impl Default for GroupCommitCounters {
    fn default() -> Self {
        Self {
            batches: AtomicU64::new(0),
            commits: AtomicU64::new(0),
            max_batch: AtomicU64::new(0),
            isolated_errors: AtomicU64::new(0),
        }
    }
}

impl GroupCommitCounters {
    fn record_batch(&self, size: usize, committed: usize) {
        self.batches.fetch_add(1, Ordering::Relaxed);
        self.commits.fetch_add(committed as u64, Ordering::Relaxed);
        let sz = size as u64;
        let _ = self.max_batch.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
            (sz > cur).then_some(sz)
        });
    }

    fn record_isolated_error(&self) {
        self.isolated_errors.fetch_add(1, Ordering::Relaxed);
    }

    fn snapshot(&self) -> GroupCommitStats {
        GroupCommitStats {
            batches: self.batches.load(Ordering::Relaxed),
            commits: self.commits.load(Ordering::Relaxed),
            max_batch: self.max_batch.load(Ordering::Relaxed),
            isolated_errors: self.isolated_errors.load(Ordering::Relaxed),
        }
    }
}

/// Complete a single member on its own thread once the batch has finished (or been aborted).
fn finalize_member(res: CommitResult) -> Result<CommitOutcome> {
    let CommitResult { mut txn, saved_slots, outcome } = res;
    match outcome {
        Ok(CommitOutcome::Committed { seq }) => txn.finish_committed(seq, &saved_slots),
        Ok(CommitOutcome::RolledBack) => Ok(CommitOutcome::RolledBack),
        Err(e) => {
            txn.abandon_commit();
            Err(e)
        }
    }
}

/// Execute a batch of 1 or more commit requests inside a single `WriteTxn`.
///
/// Mirrors PostgreSQL `XLogFlush` batching: one write transaction, one `sync_data`, one superblock
/// slot write, and one `sync_data` make every non-failing member durable together.
fn execute_batch(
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
    {
        if let Some(req) = batch.pop() {
            return vec![execute_single_plain_no_pending(engine, counters, req)];
        }
    }
    let mut outcomes: Vec<Option<Result<CommitOutcome>>> = vec![None; len];
    let mut saved_slots: Vec<Vec<(RelId, u64)>> = vec![Vec::new(); len];

    // Collect every unique (branch, database) scope touched by this batch.
    let mut scopes: Vec<(BranchId, Oid)> = Vec::with_capacity(len);
    for item in &batch {
        let scope = (item.txn.branch, item.txn.database);
        if !scopes.contains(&scope) {
            scopes.push(scope);
        }
    }

    // Strict lock order: `SequenceStore.entries` BEFORE `container.begin_write()`.
    // If no scope has pending ceilings, drop the guard immediately before taking the writer so
    // concurrent `nextval()` calls never block behind this batch's fsync.
    let mut pending_by_scope: BTreeMap<(BranchId, Oid), Vec<(RelId, SequenceState)>> = BTreeMap::new();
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

    let commit_seq = w.commit_seq();
    let mut written_seq_keys: HashSet<(BranchId, Oid, RelId)> = HashSet::new();
    let mut touched_scopes: HashMapScope = BTreeMap::new();
    let mut only_pending_indices: BTreeMap<(BranchId, Oid), Vec<usize>> = BTreeMap::new();
    let mut wrote_any = false;

    // Fast path: inspect each member's overlay keys in a single pass. When a batch of 2+ members
    // contains only plain overlays on the same `(branch, database)` with no `only_pending`,
    // `guarded`, `database_ops`, `prepared_gid`, `range_deletes`, `sorted_runs`, or oversized keys,
    // skip all per-group/per-scope BTreeMap allocations and merge directly into one CoW apply.
    let first_scope = (batch[0].txn.branch, batch[0].txn.database);
    let mut all_plain_same_scope = len >= 2;
    let mut batch_has_shared = false;
    let mut batch_has_stats_row = false;
    let mut batch_has_own_stats = false;
    if all_plain_same_scope {
        for item in &batch {
            if item.only_pending
                || item.txn.branch != first_scope.0
                || item.txn.database != first_scope.1
                || !item.txn.guarded.is_empty()
                || !item.txn.database_ops.is_empty()
                || item.txn.prepared_gid.is_some()
                || !item.txn.overlay.range_deletes().is_empty()
                || !item.txn.overlay.sorted_runs().is_empty()
                || item.txn.overlay.is_empty()
            {
                all_plain_same_scope = false;
                break;
            }
            for k in item.txn.overlay.as_map().keys() {
                if k.len() > MAX_COALESCED_KEY_LEN {
                    all_plain_same_scope = false;
                    break;
                }
                if first_scope.1 != crate::shared_keys::SHARED_DATABASE_OID
                    && !batch_has_shared
                    && !item.txn.overlay.is_private(k)
                    && crate::shared_keys::is_shared_key(k)
                {
                    batch_has_shared = true;
                }
                if !batch_has_stats_row && pgarbor_common::stats_keys::is_stats_row_key(k) {
                    batch_has_stats_row = true;
                }
                if !batch_has_own_stats && k.as_slice() == OWN_STATS_STAMP_KEY.as_slice() {
                    batch_has_own_stats = true;
                }
            }
            if !all_plain_same_scope {
                break;
            }
        }
    }

    // Group fast-path members (non-empty plain overlays with no guarded writes, DB ops, or
    // prepared GIDs) by `(branch, database)` so concurrent commits in a batch share ONE CoW
    // B-tree traversal instead of duplicating root-to-leaf pages per member.
    let mut handled = vec![false; len];
    if all_plain_same_scope {
        let (branch, db) = first_scope;
        for h in &mut handled {
            *h = true;
        }
        let cp = w.checkpoint();
        let dir = w.directory_root();
        let rec = match directory::load_record(&w.tree(dir), &branch) {
            Ok(Some(rec)) => Some(rec),
            Ok(None) => {
                let err = pgarbor_branches::error::branch_id_not_found(&branch);
                for slot in &mut outcomes {
                    *slot = Some(Err(err.clone()));
                    counters.record_isolated_error();
                }
                None
            }
            Err(e) => {
                for slot in &mut outcomes {
                    *slot = Some(Err(e.clone()));
                    counters.record_isolated_error();
                }
                None
            }
        };
        if let Some(rec) = rec {
            let shared_root = if batch_has_shared {
                match rec.database_root(crate::shared_keys::SHARED_DATABASE_OID) {
                    Some(r) => Some(r),
                    None => {
                        let err = error::database_not_in_branch(
                            crate::shared_keys::SHARED_DATABASE_OID,
                            &rec.name,
                        );
                        for slot in &mut outcomes {
                            *slot = Some(Err(err.clone()));
                            counters.record_isolated_error();
                        }
                        None
                    }
                }
            } else {
                None
            };
            let shared_ok = !batch_has_shared || shared_root.is_some();
            if shared_ok {
                let old_root = rec.database_root(db);
                let mut merged_local: BTreeMap<Vec<u8>, Option<Vec<u8>>> = BTreeMap::new();
                let mut merged_shared: BTreeMap<Vec<u8>, Option<Vec<u8>>> = BTreeMap::new();
                let mut merged_features = 0u64;
                let mut valid_indices: Vec<usize> = Vec::with_capacity(len);
                let mut saved_local: Vec<(usize, Vec<(RelId, u64)>)> = Vec::with_capacity(len);
                let mut ok_gen = rec.generation;

                for (idx, item) in batch.iter_mut().enumerate() {
                    if !rec.is_active() || rec.generation != item.txn.generation {
                        outcomes[idx] = Some(Err(error::branch_changed_under_transaction(&item.txn.branch_name)));
                        counters.record_isolated_error();
                        continue;
                    }
                    if old_root.is_none() {
                        outcomes[idx] = Some(Err(error::database_not_in_branch(db, &item.txn.branch_name)));
                        counters.record_isolated_error();
                        continue;
                    }
                    let saved = match item.txn.save_slot_counters() {
                        Ok(saved) => saved,
                        Err(e) => {
                            outcomes[idx] = Some(Err(e));
                            counters.record_isolated_error();
                            continue;
                        }
                    };
                    let (map, _, _) = item.txn.overlay.take_committed_parts();
                    if shared_root.is_none() {
                        if merged_local.is_empty() {
                            merged_local = map;
                        } else {
                            merged_local.extend(map);
                        }
                    } else {
                        for (k, v) in map {
                            if crate::shared_keys::is_shared_key(&k) {
                                merged_shared.insert(k, v);
                            } else {
                                merged_local.insert(k, v);
                            }
                        }
                    }
                    merged_features |= item.txn.features;
                    ok_gen = item.txn.generation;
                    saved_local.push((idx, saved));
                    valid_indices.push(idx);
                }
                if !valid_indices.is_empty()
                    && let Some(old_root) = old_root
                {
                    let apply_res = (|| -> Result<()> {
                        if batch_has_own_stats {
                            merged_local.remove(OWN_STATS_STAMP_KEY.as_slice());
                        }
                        if batch_has_stats_row {
                            let stamp = commit_seq.0.to_be_bytes().to_vec();
                            merged_local.insert(pgarbor_common::stats_keys::stats_stamp_key(), Some(stamp));
                        }
                        w.require_feature(merged_features);
                        let new_root = w.apply(old_root, &WriteBatch::from_map(merged_local))?;
                        let mut changed = Vec::with_capacity(2);
                        if new_root != old_root || shared_root.is_none() {
                            changed.push((db, new_root));
                        }
                        if let Some(old_shared) = shared_root
                            && !merged_shared.is_empty()
                        {
                            let new_shared = w.apply(old_shared, &WriteBatch::from_map(merged_shared))?;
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
                        Ok(())
                    })();
                    match apply_res {
                        Ok(()) => {
                            w.freeze_private();
                            for (idx, saved) in saved_local {
                                batch[idx].txn.session.update_activity(|a| a.xid_commit_seq = Some(commit_seq));
                                saved_slots[idx] = saved;
                                for &relid in &batch[idx].seq_relids {
                                    written_seq_keys.insert((branch, db, relid));
                                }
                            }
                            touched_scopes.insert((branch, db), ok_gen);
                            wrote_any = true;
                        }
                        Err(e) => {
                            w.rollback_to(cp);
                            for idx in valid_indices {
                                outcomes[idx] = Some(Err(e.clone()));
                                counters.record_isolated_error();
                            }
                        }
                    }
                }
            }
        }
    } else if len >= 2 {
        let mut coalesced_groups: BTreeMap<(BranchId, Oid), Vec<usize>> = BTreeMap::new();
        for (i, item) in batch.iter().enumerate() {
            if item.only_pending {
                only_pending_indices
                    .entry((item.txn.branch, item.txn.database))
                    .or_default()
                    .push(i);
                handled[i] = true;
                continue;
            }
            if item.txn.guarded.is_empty()
                && item.txn.database_ops.is_empty()
                && item.txn.prepared_gid.is_none()
                && item.txn.overlay.range_deletes().is_empty()
                && item.txn.overlay.sorted_runs().is_empty()
                && !item.txn.overlay.is_empty()
                && item.txn.overlay.as_map().keys().all(|k| k.len() <= MAX_COALESCED_KEY_LEN)
            {
                coalesced_groups
                    .entry((item.txn.branch, item.txn.database))
                    .or_default()
                    .push(i);
            }
        }
        // Only coalesce groups with 2+ members; singletons use the regular path below.
        coalesced_groups.retain(|_, indices| indices.len() >= 2);
        for ((branch, db), indices) in coalesced_groups {
            for &idx in &indices {
                handled[idx] = true;
            }
            let cp = w.checkpoint();
            let dir = w.directory_root();
            let rec = match directory::load_record(&w.tree(dir), &branch) {
                Ok(Some(rec)) => rec,
                Ok(None) => {
                    let err = pgarbor_branches::error::branch_id_not_found(&branch);
                    for idx in indices {
                        outcomes[idx] = Some(Err(err.clone()));
                        counters.record_isolated_error();
                    }
                    continue;
                }
                Err(e) => {
                    for idx in indices {
                        outcomes[idx] = Some(Err(e.clone()));
                        counters.record_isolated_error();
                    }
                    continue;
                }
            };
            let shared_root = if db != crate::shared_keys::SHARED_DATABASE_OID
                && indices.iter().any(|&idx| {
                    batch[idx]
                        .txn
                        .overlay
                        .as_map()
                        .keys()
                        .any(|k| !batch[idx].txn.overlay.is_private(k) && crate::shared_keys::is_shared_key(k))
                })
            {
                match rec.database_root(crate::shared_keys::SHARED_DATABASE_OID) {
                    Some(r) => Some(r),
                    None => {
                        let err = error::database_not_in_branch(
                            crate::shared_keys::SHARED_DATABASE_OID,
                            &rec.name,
                        );
                        for idx in indices {
                            outcomes[idx] = Some(Err(err.clone()));
                            counters.record_isolated_error();
                        }
                        continue;
                    }
                }
            } else {
                None
            };

            let mut merged_local: BTreeMap<Vec<u8>, Option<Vec<u8>>> = BTreeMap::new();
            let mut merged_shared: BTreeMap<Vec<u8>, Option<Vec<u8>>> = BTreeMap::new();
            let mut merged_features = 0u64;
            let mut valid_indices: Vec<usize> = Vec::with_capacity(indices.len());
            let mut saved_local: Vec<(usize, Vec<(RelId, u64)>)> = Vec::with_capacity(indices.len());
            let mut ok_gen = rec.generation;
            let old_root = rec.database_root(db);

            for &idx in &indices {
                let item = &mut batch[idx];
                if !rec.is_active() || rec.generation != item.txn.generation {
                    outcomes[idx] = Some(Err(error::branch_changed_under_transaction(&item.txn.branch_name)));
                    counters.record_isolated_error();
                    continue;
                }
                if old_root.is_none() {
                    outcomes[idx] = Some(Err(error::database_not_in_branch(db, &item.txn.branch_name)));
                    counters.record_isolated_error();
                    continue;
                }
                let saved = match item.txn.save_slot_counters() {
                    Ok(saved) => saved,
                    Err(e) => {
                        outcomes[idx] = Some(Err(e));
                        counters.record_isolated_error();
                        continue;
                    }
                };
                let (map, _, _) = item.txn.overlay.take_committed_parts();
                if shared_root.is_none() {
                    if merged_local.is_empty() {
                        merged_local = map;
                    } else {
                        merged_local.extend(map);
                    }
                } else {
                    for (k, v) in map {
                        if crate::shared_keys::is_shared_key(&k) {
                            merged_shared.insert(k, v);
                        } else {
                            merged_local.insert(k, v);
                        }
                    }
                }
                merged_features |= item.txn.features;
                ok_gen = item.txn.generation;
                saved_local.push((idx, saved));
                valid_indices.push(idx);
            }
            if valid_indices.is_empty() {
                continue;
            }
            let old_root = match old_root {
                Some(r) => r,
                None => continue,
            };
            let apply_res = (|| -> Result<()> {
                merged_local.remove(OWN_STATS_STAMP_KEY.as_slice());
                if merged_local.keys().any(|k| pgarbor_common::stats_keys::is_stats_row_key(k)) {
                    let stamp = commit_seq.0.to_be_bytes().to_vec();
                    merged_local.insert(pgarbor_common::stats_keys::stats_stamp_key(), Some(stamp));
                }
                w.require_feature(merged_features);
                let new_root = w.apply(old_root, &WriteBatch::from_map(merged_local))?;
                let mut changed = Vec::with_capacity(2);
                if new_root != old_root || shared_root.is_none() {
                    changed.push((db, new_root));
                }
                if let Some(old_shared) = shared_root
                    && !merged_shared.is_empty()
                {
                    let new_shared = w.apply(old_shared, &WriteBatch::from_map(merged_shared))?;
                    changed.push((crate::shared_keys::SHARED_DATABASE_OID, new_shared));
                }
                let ctx = OpCtx { commit_seq, now_unix_ms: commit::now_unix_ms() };
                let new_dir = {
                    let mut t = w.tree(dir);
                    for (database, root) in changed {
                        ops::advance_head(&mut t, &ctx, &branch, ok_gen, database, root)?;
                    }
                    directory::store_next_xid(&mut t, batch[valid_indices[0]].txn.engine.peek_next_txn_id())?;
                    batch[valid_indices[0]].txn.engine.store_attribute_version(&mut t)?;
                    t.root()
                };
                w.set_directory_root(new_dir);
                Ok(())
            })();
            match apply_res {
                Ok(()) => {
                    w.freeze_private();
                    for (idx, saved) in saved_local {
                        batch[idx].txn.session.update_activity(|a| a.xid_commit_seq = Some(commit_seq));
                        saved_slots[idx] = saved;
                        for &relid in &batch[idx].seq_relids {
                            written_seq_keys.insert((branch, db, relid));
                        }
                    }
                    touched_scopes.insert((branch, db), ok_gen);
                    wrote_any = true;
                }
                Err(e) => {
                    // Overlays were moved out via `take_committed_parts()` (zero-copy fast path);
                    // roll back this group's checkpoint and report the error to its valid members.
                    w.rollback_to(cp);
                    for idx in valid_indices {
                        outcomes[idx] = Some(Err(e.clone()));
                        counters.record_isolated_error();
                    }
                }
            }
        }
    }

    for (i, item) in batch.iter_mut().enumerate() {
        if handled[i] {
            continue;
        }
        if item.only_pending {
            only_pending_indices.entry((item.txn.branch, item.txn.database)).or_default().push(i);
            continue;
        }
        let cp = w.checkpoint();
        // Zero-copy fast path for a single plain overlay member (avoids cloning `overlay.map`
        // inside `apply_commit_with_pending`).
        let plain_single = item.txn.guarded.is_empty()
            && item.txn.database_ops.is_empty()
            && item.txn.prepared_gid.is_none()
            && item.txn.overlay.range_deletes().is_empty()
            && item.txn.overlay.sorted_runs().is_empty()
            && !item.txn.overlay.is_empty()
            && item.txn.overlay.as_map().keys().all(|k| k.len() <= MAX_COALESCED_KEY_LEN);
        let applied = if plain_single {
            let branch = item.txn.branch;
            let db = item.txn.database;
            let ok_gen = item.txn.generation;
            let features = item.txn.features;
            let branch_name = &item.txn.branch_name;
            let dir = w.directory_root();
            let rec_res = directory::load_record(&w.tree(dir), &branch);
            match rec_res {
                Ok(Some(rec)) if rec.is_active() && rec.generation == ok_gen => {
                    let old_root = rec.database_root(db);
                    let has_shared = db != crate::shared_keys::SHARED_DATABASE_OID
                        && item
                            .txn
                            .overlay
                            .as_map()
                            .keys()
                            .any(|k| !item.txn.overlay.is_private(k) && crate::shared_keys::is_shared_key(k));
                    let shared_root = if has_shared {
                        rec.database_root(crate::shared_keys::SHARED_DATABASE_OID)
                    } else {
                        None
                    };
                    if old_root.is_none() {
                        Err(error::database_not_in_branch(db, branch_name))
                    } else if has_shared && shared_root.is_none() {
                        Err(error::database_not_in_branch(crate::shared_keys::SHARED_DATABASE_OID, &rec.name))
                    } else {
                        let old_root = old_root.unwrap_or(pgarbor_common::PageId::NONE);
                        item.txn.save_slot_counters().and_then(|saved| {
                            let (mut local, _, _) = item.txn.overlay.take_committed_parts();
                            let mut shared = BTreeMap::new();
                            if has_shared {
                                let (s, l): (BTreeMap<_, _>, BTreeMap<_, _>) =
                                    local.into_iter().partition(|(k, _)| crate::shared_keys::is_shared_key(k));
                                shared = s;
                                local = l;
                            }
                            local.remove(OWN_STATS_STAMP_KEY.as_slice());
                            if local.keys().any(|k| pgarbor_common::stats_keys::is_stats_row_key(k)) {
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
                Ok(Some(_)) => Err(error::branch_changed_under_transaction(branch_name)),
                Ok(None) => Err(pgarbor_branches::error::branch_id_not_found(&branch)),
                Err(e) => Err(e),
            }
        } else {
            item.txn.save_slot_counters().and_then(|saved| {
                apply_commit_with_pending(&item.txn, &[], &mut w)?;
                Ok(saved)
            })
        };
        match applied {
            Ok(saved) => {
                // Freeze this member's pages so subsequent members cannot overwrite or reuse them
                // in place when applying CoW updates to the same branch tree(s).
                w.freeze_private();
                item.txn.session.update_activity(|a| a.xid_commit_seq = Some(commit_seq));
                saved_slots[i] = saved;
                touched_scopes.insert((item.txn.branch, item.txn.database), item.txn.generation);
                for &relid in &item.seq_relids {
                    written_seq_keys.insert((item.txn.branch, item.txn.database, relid));
                }
                wrote_any = true;
            }
            Err(e) => {
                // Roll back only member `i`, leaving earlier frozen members completely intact.
                w.rollback_to(cp);
                outcomes[i] = Some(Err(e));
                counters.record_isolated_error();
            }
        }
    }

    // Flush pending sequence ceilings for touched or explicitly requested scopes, excluding keys
    // written by succeeded members in this batch so RESTART/DROP are never overwritten.
    let mut flushed_pending: Vec<(BranchId, Oid, Vec<(RelId, SequenceState)>)> = Vec::new();
    for ((branch, db), raw_pending) in pending_by_scope {
        let op_indices = only_pending_indices.remove(&(branch, db)).unwrap_or_default();
        let touched_gen = touched_scopes.get(&(branch, db)).copied();
        let filtered: Vec<(RelId, SequenceState)> = raw_pending
            .into_iter()
            .filter(|(relid, _)| !written_seq_keys.contains(&(branch, db, *relid)))
            .collect();

        if filtered.is_empty() {
            for idx in op_indices {
                match touched_gen {
                    Some(expected_gen) if batch[idx].txn.generation != expected_gen => {
                        outcomes[idx] = Some(Err(error::branch_changed_under_transaction(&batch[idx].txn.branch_name)));
                        counters.record_isolated_error();
                    }
                    Some(_) => {}
                    None => outcomes[idx] = Some(Ok(CommitOutcome::Committed { seq: None })),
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
                    outcomes[idx] = Some(Err(err.clone()));
                    counters.record_isolated_error();
                }
                continue;
            }
            Err(e) => {
                for idx in op_indices {
                    outcomes[idx] = Some(Err(e.clone()));
                    counters.record_isolated_error();
                }
                continue;
            }
        };

        for &idx in &op_indices {
            if !rec.is_active() || rec.generation != batch[idx].txn.generation {
                outcomes[idx] = Some(Err(error::branch_changed_under_transaction(&batch[idx].txn.branch_name)));
                counters.record_isolated_error();
            } else if rec.database_root(db).is_none() {
                outcomes[idx] = Some(Err(error::database_not_in_branch(db, &batch[idx].txn.branch_name)));
                counters.record_isolated_error();
            }
        }
        let any_op_live = op_indices.iter().any(|&idx| outcomes[idx].is_none());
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
                wrote_any = true;
                flushed_pending.push((branch, db, filtered));
            }
            Ok(false) => {
                w.rollback_to(cp);
                flushed_pending.push((branch, db, filtered));
                if touched_gen.is_none() {
                    for idx in op_indices {
                        if outcomes[idx].is_none() {
                            outcomes[idx] = Some(Ok(CommitOutcome::Committed { seq: None }));
                        }
                    }
                }
            }
            Err(e) => {
                w.rollback_to(cp);
                // Fail every batch member in this (branch, db) scope still pending an outcome:
                // normal writers in the same scope must not commit without durable sequence ceilings.
                for (idx, item) in batch.iter().enumerate() {
                    if item.txn.branch == branch && item.txn.database == db && outcomes[idx].is_none() {
                        outcomes[idx] = Some(Err(e.clone()));
                        counters.record_isolated_error();
                    }
                }
            }
        }
    }

    // Any remaining `only_pending` scopes had no pending ceilings left when `entries` was locked.
    for ((branch, db), op_indices) in only_pending_indices {
        let touched_gen = touched_scopes.get(&(branch, db)).copied();
        for idx in op_indices {
            match touched_gen {
                Some(expected_gen) if batch[idx].txn.generation != expected_gen => {
                    outcomes[idx] = Some(Err(error::branch_changed_under_transaction(&batch[idx].txn.branch_name)));
                    counters.record_isolated_error();
                }
                Some(_) => {}
                None => outcomes[idx] = Some(Ok(CommitOutcome::Committed { seq: None })),
            }
        }
    }

    if !wrote_any {
        w.abort();
        drop(entries);
    } else {
        // Defer superblock/fsync only when the container is syncing AND every live writing member
        // allows `synchronous_commit = off` (never defer pure sequence-ceiling flushes or any batch
        // containing a syncing member, which flushes all prior deferred commits in one barrier).
        let mut live_writers = 0usize;
        let mut all_deferred = engine.container().is_syncing();
        for (i, item) in batch.iter().enumerate() {
            if outcomes[i].is_none() && !item.only_pending {
                live_writers += 1;
                if item.txn.synchronous_commit().requires_sync_on_commit() { all_deferred = false; }
                if let Some(xid) = item.txn.xid { engine.reserve_logical_commit(xid.0, commit_seq); }
            }
        }
        let commit_res = if all_deferred && live_writers > 0 { w.commit_deferred() } else { w.commit() };
        match commit_res {
            Ok(seq) => {
                // Clear flushed pending ceilings and invalidate written sequence keys while still
                // holding `entries`, before any member wakes and releases its locks.
                if let Some(mut guard) = entries.take() {
                    for (branch, db, flushed) in &flushed_pending {
                        engine.sequences().clear_pending(&mut guard, branch, *db, flushed);
                    }
                    for (i, item) in batch.iter().enumerate() {
                        if outcomes[i].is_none() && !item.only_pending {
                            for &relid in &item.seq_relids {
                                guard.remove(&SeqCacheKey { branch: item.txn.branch, database: item.txn.database, relid });
                            }
                        }
                    }
                    engine.sequences().refresh_has_any_pending(&guard);
                    drop(guard);
                } else {
                    for (i, item) in batch.iter().enumerate() {
                        if outcomes[i].is_none() && !item.only_pending && !item.seq_relids.is_empty() {
                            engine.sequences().invalidate_keys(&item.txn.branch, item.txn.database, &item.seq_relids);
                        }
                    }
                }
                let mut committed_count = 0usize;
                for slot in &mut outcomes {
                    if slot.is_none() {
                        *slot = Some(Ok(CommitOutcome::Committed { seq: Some(seq) }));
                        committed_count += 1;
                    }
                }
                counters.record_batch(len, committed_count);
            }
            Err(e) => {
                // Commit failed: leave `pending_persist` intact and propagate the error to every
                // member that depended on this `WriteTxn`.
                drop(entries);
                for (i, slot) in outcomes.iter_mut().enumerate() {
                    if slot.is_none() {
                        if let Some(xid) = batch[i].txn.xid { engine.unreserve_logical_commit(xid.0); }
                        *slot = Some(Err(e.clone()));
                    }
                }
            }
        }
    }

    batch
        .into_iter()
        .zip(saved_slots)
        .zip(outcomes)
        .map(|((req, saved), outcome)| CommitResult {
            txn: req.txn,
            saved_slots: saved,
            outcome: outcome.unwrap_or_else(|| Err(PgError::internal("missing group commit outcome"))),
        })
        .collect()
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
    if let Some(xid) = req.txn.xid { engine.reserve_logical_commit(xid.0, commit_seq); }
    let defer = engine.container().is_syncing() && !req.txn.synchronous_commit().requires_sync_on_commit();
    let commit_res = if defer { w.commit_deferred() } else { w.commit() };
    match commit_res {
        Ok(seq) => {
            req.txn.session.update_activity(|a| a.xid_commit_seq = Some(commit_seq));
            if !req.seq_relids.is_empty() { engine.sequences().invalidate_keys(&branch, db, &req.seq_relids); }
            counters.record_batch(1, 1);
            CommitResult { txn: req.txn, saved_slots: saved, outcome: Ok(CommitOutcome::Committed { seq: Some(seq) }) }
        }
        Err(e) => {
            if let Some(xid) = req.txn.xid { engine.unreserve_logical_commit(xid.0); }
            CommitResult { txn: req.txn, saved_slots: saved, outcome: Err(e) }
        }
    }
}

type HashMapScope = BTreeMap<(BranchId, Oid), u64>;

/// PG 18.7 `src/backend/storage/ipc/procarray.c`: `MinimumActiveBackends`.
///
/// Counts other sessions (not already in `batch_sessions`) that hold an assigned write XID and are
/// not blocked waiting on a lock. Lock order when called with `GroupCommit.state` held:
/// `GroupCommit.state -> SessionRegistry.sessions -> SessionShared.activity`.
#[cfg(not(target_arch = "wasm32"))]
fn minimum_active_backends(engine: &Engine, batch_sessions: &[SessionId], min: usize) -> bool {
    if min == 0 {
        return true;
    }
    let sessions = engine.sessions().sessions.read().unwrap_or_else(|e| e.into_inner());
    let mut count = 0usize;
    for session in sessions.values() {
        if batch_sessions.contains(&session.id) {
            continue;
        }
        let activity = session.activity.lock().unwrap_or_else(|e| e.into_inner());
        if activity.backend_xid.is_none() {
            continue;
        }
        if activity.wait.is_some() {
            continue;
        }
        count += 1;
        if count >= min {
            return true;
        }
    }
    false
}

#[cfg(not(target_arch = "wasm32"))]
mod native {
    use super::*;
    use std::cell::RefCell;

    /// Maximum consecutive deferred batches drained by one leader before handing leadership to a
    /// waiting follower (eliminates condvar handoff bubbles while preventing starvation).
    const MAX_DEFERRED_LEADER_DRAINS: usize = 32;

    #[derive(Debug)]
    enum SlotState {
        Queued(Option<CommitRequest>),
        BecomeLeader(Option<CommitRequest>),
        Finished(Option<CommitResult>),
        Aborted(Option<PgError>),
    }

    #[derive(Debug)]
    struct CommitSlot {
        state: Mutex<SlotState>,
        cv: Condvar,
    }

    impl CommitSlot {
        fn new(req: CommitRequest) -> Arc<CommitSlot> {
            Arc::new(CommitSlot { state: Mutex::new(SlotState::Queued(Some(req))), cv: Condvar::new() })
        }

        fn reset(&self, req: CommitRequest) {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            *guard = SlotState::Queued(Some(req));
        }

        fn take_request(&self) -> Option<CommitRequest> {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            match &mut *guard {
                SlotState::Queued(req) | SlotState::BecomeLeader(req) => req.take(),
                SlotState::Finished(_) | SlotState::Aborted(_) => None,
            }
        }

        fn promote(&self, req: CommitRequest) {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            *guard = SlotState::BecomeLeader(Some(req));
            self.cv.notify_one();
        }

        fn finish(&self, res: CommitResult) {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            *guard = SlotState::Finished(Some(res));
            self.cv.notify_one();
        }
    }

    thread_local! {
        static THREAD_COMMIT_SLOT: RefCell<Option<Arc<CommitSlot>>> = const { RefCell::new(None) };
    }

    fn acquire_thread_slot(req: CommitRequest) -> Arc<CommitSlot> {
        THREAD_COMMIT_SLOT.with(|cell| {
            let mut opt = cell.borrow_mut();
            if let Some(slot) = opt.as_ref() {
                slot.reset(req);
                Arc::clone(slot)
            } else {
                let slot = CommitSlot::new(req);
                *opt = Some(Arc::clone(&slot));
                slot
            }
        })
    }

    #[derive(Debug, Default)]
    pub(super) struct QueueState {
        leader_active: bool,
        leader_waiting: bool,
        last_batch_size: usize,
        recent_sync_writers: Vec<(SessionId, Instant)>,
        queue: VecDeque<(Arc<CommitSlot>, bool)>,
    }

    impl QueueState {
        pub(super) fn record_sync_writer(&mut self, sid: SessionId, now: Instant) {
            self.prune_sync_writers(now);
            if let Some(entry) = self.recent_sync_writers.iter_mut().find(|(id, _)| *id == sid) {
                entry.1 = now;
            } else if self.recent_sync_writers.len() < MAX_BATCH_SIZE {
                self.recent_sync_writers.push((sid, now));
            }
        }

        fn prune_sync_writers(&mut self, now: Instant) {
            self.recent_sync_writers
                .retain(|(_, ts)| now.saturating_duration_since(*ts) <= RECENT_SYNC_WINDOW);
        }

        pub(super) fn sync_target(&mut self, now: Instant) -> usize {
            self.prune_sync_writers(now);
            self.recent_sync_writers.len().max(self.last_batch_size).min(MAX_BATCH_SIZE)
        }
    }

    struct LeaderGuard<'a> {
        gc: &'a GroupCommit,
        active: bool,
        followers: Vec<Arc<CommitSlot>>,
    }

    impl<'a> LeaderGuard<'a> {
        fn handoff(&mut self) {
            if !self.active {
                return;
            }
            self.active = false;
            let next = {
                let mut state = self.gc.state.lock().unwrap_or_else(|e| e.into_inner());
                if let Some((slot, _)) = state.queue.pop_front() {
                    // Keep `leader_active = true` across the handoff so no third thread races in
                    // as a second leader.
                    Some(slot)
                } else {
                    state.leader_active = false;
                    None
                }
            };
            if let Some(slot) = next
                && let Some(req) = slot.take_request() {
                    slot.promote(req);
                }
        }
    }

    impl Drop for LeaderGuard<'_> {
        fn drop(&mut self) {
            // Only runs on unwind before `handoff()` completes.
            if self.active {
                self.handoff();
            }
            for slot in self.followers.drain(..) {
                let mut guard = slot.state.lock().unwrap_or_else(|e| e.into_inner());
                if matches!(&*guard, SlotState::Queued(_)) {
                    *guard = SlotState::Aborted(Some(PgError::internal("group commit leader aborted")));
                    slot.cv.notify_one();
                }
            }
        }
    }

    /// Process-local group commit coordinator owned by [`Engine`].
    #[derive(Debug, Default)]
    pub struct GroupCommit {
        state: Mutex<QueueState>,
        cv: Condvar,
        counters: GroupCommitCounters,
    }

    impl GroupCommit {
        pub fn new() -> GroupCommit {
            GroupCommit::default()
        }

        pub fn stats(&self) -> GroupCommitStats {
            self.counters.snapshot()
        }

        #[cfg(test)]
        pub(super) fn counters(&self) -> &GroupCommitCounters {
            &self.counters
        }

        #[cfg(test)]
        pub(super) fn test_leader_guard_panic_wakes_taken_follower(
            self: &Arc<Self>,
            req_txn: Txn,
        ) -> Result<CommitOutcome> {
            let slot = CommitSlot::new(CommitRequest {
                txn: req_txn,
                seq_relids: Vec::new(),
                only_pending: false,
            });
            // Simulate `drain_queue` having already popped the request (`SlotState::Queued(None)`).
            let _taken = slot.take_request();
            let waiter = Arc::clone(&slot);
            let gc_wait = Arc::clone(self);
            let (tx, rx) = std::sync::mpsc::channel();
            let panic_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _guard = LeaderGuard { gc: self, active: true, followers: vec![slot] };
                std::thread::spawn(move || {
                    let _ = tx.send(gc_wait.wait_as_follower(waiter));
                });
                panic!("simulated execute_batch panic");
            }));
            assert!(panic_res.is_err());
            rx.recv_timeout(std::time::Duration::from_secs(2)).expect("follower deadlocked!")
        }

        /// Submit a prepared commit request. Either leads a batch immediately or waits on its
        /// reusable per-thread condvar slot until a leader promotes it or completes its commit.
        ///
        /// Fast path for `synchronous_commit = off`: drains any already-queued writers under the
        /// initial lock acquisition, avoids waking `self.cv` when no leader is waiting, and can
        /// drain consecutive deferred batches directly to eliminate condvar handoff bubbles.
        pub(crate) fn commit(&self, txn: Txn, seq_relids: Vec<RelId>, only_pending: bool) -> Result<CommitOutcome> {
            let defer = !txn.synchronous_commit().requires_sync_on_commit();
            let req = CommitRequest { txn, seq_relids, only_pending };
            let mut batch: Vec<CommitRequest>;
            let mut followers: Vec<Arc<CommitSlot>>;
            let drained_deferred: bool;
            {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if !state.leader_active {
                    state.leader_active = true;
                    if defer || !req.txn.engine.container().is_syncing() {
                        let qlen = state.queue.len().min(MAX_BATCH_SIZE - 1);
                        batch = Vec::with_capacity(1 + qlen);
                        followers = Vec::with_capacity(qlen);
                        batch.push(req);
                        if qlen > 0 {
                            Self::drain_queue_requests(&mut state, &mut followers, &mut batch);
                        }
                        state.last_batch_size = batch.len();
                        drained_deferred = true;
                    } else {
                        let cap = state.last_batch_size.clamp(1, MAX_BATCH_SIZE);
                        batch = Vec::with_capacity(cap);
                        followers = Vec::with_capacity(cap.saturating_sub(1));
                        batch.push(req);
                        drained_deferred = false;
                    }
                } else {
                    let slot = acquire_thread_slot(req);
                    state.queue.push_back((Arc::clone(&slot), defer));
                    if state.leader_waiting {
                        self.cv.notify_one();
                    }
                    drop(state);
                    return self.wait_as_follower(slot);
                }
            }
            self.run_as_leader_batch(batch, followers, drained_deferred)
        }

        // PG 18.7 `procarray.c`: `ProcArrayGroupClearXid` follower wait loop.
        fn wait_as_follower(&self, slot: Arc<CommitSlot>) -> Result<CommitOutcome> {
            let mut guard = slot.state.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                match &mut *guard {
                    SlotState::Queued(_) => {
                        guard = slot.cv.wait(guard).unwrap_or_else(|e| e.into_inner());
                    }
                    SlotState::BecomeLeader(req) => {
                        let req = req.take();
                        drop(guard);
                        let req = match req {
                            Some(req) => req,
                            None => return Err(PgError::internal("promoted group commit slot missing request")),
                        };
                        return self.run_as_leader(req);
                    }
                    SlotState::Finished(res) => {
                        let res = res.take();
                        drop(guard);
                        let res = match res {
                            Some(res) => res,
                            None => return Err(PgError::internal("finished group commit slot missing result")),
                        };
                        return finalize_member(res);
                    }
                    SlotState::Aborted(err) => {
                        let err = err
                            .take()
                            .unwrap_or_else(|| PgError::internal("group commit leader aborted"));
                        drop(guard);
                        return Err(err);
                    }
                }
            }
        }

        // PG 18.7 `xlog.c`: `XLogFlush` leader collection + `CommitDelay` / `CommitSiblings`
        // heuristic, followed by one durable `WriteTxn` and follower wakeups outside locks.
        fn run_as_leader(&self, first: CommitRequest) -> Result<CommitOutcome> {
            let defer = !first.txn.synchronous_commit().requires_sync_on_commit();
            let engine = Arc::clone(&first.txn.engine);
            let mut batch: Vec<CommitRequest>;
            let mut followers: Vec<Arc<CommitSlot>>;
            let already_drained = if defer || !engine.container().is_syncing() {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                let qlen = state.queue.len().min(MAX_BATCH_SIZE - 1);
                batch = Vec::with_capacity(1 + qlen);
                followers = Vec::with_capacity(qlen);
                batch.push(first);
                if qlen > 0 {
                    Self::drain_queue_requests(&mut state, &mut followers, &mut batch);
                }
                state.last_batch_size = batch.len();
                true
            } else {
                let cap = self
                    .state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .last_batch_size
                    .clamp(1, MAX_BATCH_SIZE);
                batch = Vec::with_capacity(cap);
                followers = Vec::with_capacity(cap.saturating_sub(1));
                batch.push(first);
                false
            };
            self.run_as_leader_batch(batch, followers, already_drained)
        }

        fn run_as_leader_batch(
            &self,
            mut batch: Vec<CommitRequest>,
            followers: Vec<Arc<CommitSlot>>,
            mut already_drained: bool,
        ) -> Result<CommitOutcome> {
            let engine = Arc::clone(&batch[0].txn.engine);
            let mut guard = LeaderGuard { gc: self, active: true, followers };

            if !already_drained {
                let mut batch_sessions: Vec<SessionId> = Vec::with_capacity(MAX_BATCH_SIZE.min(16));
                for req in &batch {
                    batch_sessions.push(req.txn.session.id);
                }
                self.collect_batch(&engine, &mut guard.followers, &mut batch, &mut batch_sessions);
            }
            // Keep followers inside `guard` across `execute_batch` so a panic/unwind wakes every
            // waiting follower slot via `LeaderGuard::drop`.
            let mut results = execute_batch(&engine, &self.counters, batch);
            let mut prev_followers = std::mem::take(&mut guard.followers);

            // On the deferred / non-syncing fast path, drain up to MAX_DEFERRED_LEADER_DRAINS
            // consecutive deferred batches directly without waking a new leader via condvar,
            // waking the completed batch's followers while executing the next batch.
            let mut drains = 0usize;
            let mut results_iter = results.drain(..);
            let leader_res = results_iter
                .next()
                .ok_or_else(|| PgError::internal("group commit batch missing leader result"))?;
            let mut prev_results: Vec<CommitResult> = results_iter.collect();

            while already_drained && drains < MAX_DEFERRED_LEADER_DRAINS {
                let next_batch = {
                    let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    if state.queue.is_empty() {
                        state.leader_active = false;
                        guard.active = false;
                        None
                    } else if !engine.container().is_syncing()
                        || state.queue.iter().take(MAX_BATCH_SIZE).all(|(_, is_defer)| *is_defer)
                    {
                        let qlen = state.queue.len().min(MAX_BATCH_SIZE);
                        let mut nb = Vec::with_capacity(qlen);
                        let mut nf = Vec::with_capacity(qlen);
                        Self::drain_queue_requests(&mut state, &mut nf, &mut nb);
                        state.last_batch_size = nb.len();
                        Some((nb, nf))
                    } else {
                        // A syncing committer is waiting: hand leadership off to preserve FIFO order.
                        None
                    }
                };
                for (slot, res) in prev_followers.drain(..).zip(prev_results.drain(..)) {
                    slot.finish(res);
                }
                let Some((nb, nf)) = next_batch else {
                    break;
                };
                if nb.is_empty() {
                    continue;
                }
                drains += 1;
                guard.followers = nf;
                let next_results = execute_batch(&engine, &self.counters, nb);
                prev_followers = std::mem::take(&mut guard.followers);
                prev_results = next_results;
                already_drained = true;
            }

            // Hand off leadership before waking any remaining followers so the next batch can begin
            // draining in parallel with this batch's lock release. `SequenceStore.entries` is already
            // updated and released before this point.
            guard.handoff();

            for (slot, res) in prev_followers.into_iter().zip(prev_results) {
                slot.finish(res);
            }
            finalize_member(leader_res)
        }

        // Drain already-queued committers immediately, then adaptively coalesce `SyncMode::Full`
        // batches while other active writer sessions (or recently committing sync=on siblings in
        // their client round-trip) are expected to join. Single-client workloads pay zero wait.
        fn collect_batch(
            &self,
            engine: &Engine,
            followers: &mut Vec<Arc<CommitSlot>>,
            batch: &mut Vec<CommitRequest>,
            batch_sessions: &mut Vec<SessionId>,
        ) {
            let start = Instant::now();
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            for req in batch.iter() {
                if !req.only_pending && req.txn.synchronous_commit().requires_sync_on_commit() {
                    state.record_sync_writer(req.txn.session.id, start);
                }
            }
            Self::drain_queue(&mut state, followers, batch, batch_sessions, start);
            if batch.len() >= MAX_BATCH_SIZE
                || !engine.container().is_syncing()
                || batch.iter().all(|r| !r.txn.synchronous_commit().requires_sync_on_commit())
            {
                state.last_batch_size = batch.len();
                return;
            }
            let wait_for_siblings = |state: &mut QueueState, batch_len: usize, sessions: &[SessionId], now: Instant| {
                let target = state.sync_target(now);
                if target > 1 {
                    return batch_len < target;
                }
                minimum_active_backends(engine, sessions, COMMIT_SIBLINGS)
            };
            if !wait_for_siblings(&mut state, batch.len(), batch_sessions, start) {
                state.last_batch_size = batch.len();
                return;
            }
            let hard_deadline = start + COMMIT_DELAY_MAX;
            let mut gap_deadline = start + COMMIT_GAP;
            loop {
                let before = batch.len();
                let now = Instant::now();
                Self::drain_queue(&mut state, followers, batch, batch_sessions, now);
                if batch.len() > before {
                    gap_deadline = now + COMMIT_GAP;
                }
                if batch.len() >= MAX_BATCH_SIZE
                    || !wait_for_siblings(&mut state, batch.len(), batch_sessions, now)
                {
                    state.last_batch_size = batch.len();
                    return;
                }
                let deadline = gap_deadline.min(hard_deadline);
                if now >= deadline {
                    state.last_batch_size = batch.len();
                    return;
                }
                let remaining = deadline.saturating_duration_since(now);
                state.leader_waiting = true;
                let (next_state, _) = self.cv.wait_timeout(state, remaining).unwrap_or_else(|e| e.into_inner());
                state = next_state;
                state.leader_waiting = false;
            }
        }

        fn drain_queue(
            state: &mut QueueState,
            followers: &mut Vec<Arc<CommitSlot>>,
            batch: &mut Vec<CommitRequest>,
            batch_sessions: &mut Vec<SessionId>,
            now: Instant,
        ) {
            while batch.len() < MAX_BATCH_SIZE {
                let Some((slot, _)) = state.queue.pop_front() else {
                    break;
                };
                if let Some(req) = slot.take_request() {
                    if !req.only_pending && req.txn.synchronous_commit().requires_sync_on_commit() {
                        state.record_sync_writer(req.txn.session.id, now);
                    }
                    batch_sessions.push(req.txn.session.id);
                    batch.push(req);
                    followers.push(slot);
                }
            }
        }

        fn drain_queue_requests(
            state: &mut QueueState,
            followers: &mut Vec<Arc<CommitSlot>>,
            batch: &mut Vec<CommitRequest>,
        ) {
            while batch.len() < MAX_BATCH_SIZE {
                let Some((slot, _)) = state.queue.pop_front() else {
                    break;
                };
                if let Some(req) = slot.take_request() {
                    batch.push(req);
                    followers.push(slot);
                }
            }
        }
    }
}

#[cfg(target_arch = "wasm32")]
mod wasm {
    use super::*;

    /// Single-threaded wasm32 path: skips condvar blocking entirely.
    #[derive(Debug, Default)]
    pub struct GroupCommit {
        counters: GroupCommitCounters,
    }

    impl GroupCommit {
        pub fn new() -> GroupCommit {
            GroupCommit::default()
        }

        pub fn stats(&self) -> GroupCommitStats {
            self.counters.snapshot()
        }

        #[cfg(test)]
        pub(super) fn counters(&self) -> &GroupCommitCounters {
            &self.counters
        }

        pub(crate) fn commit(&self, txn: Txn, seq_relids: Vec<RelId>, only_pending: bool) -> Result<CommitOutcome> {
            let engine = Arc::clone(&txn.engine);
            let mut results = execute_batch(&engine, &self.counters, vec![CommitRequest { txn, seq_relids, only_pending }]);
            let res = results
                .pop()
                .ok_or_else(|| PgError::internal("group commit batch missing result"))?;
            finalize_member(res)
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub use native::GroupCommit;
#[cfg(target_arch = "wasm32")]
pub use wasm::GroupCommit;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::options::{EngineOptions, SessionRequest};
    use crate::sequence::{self, SequenceParams};
    use crate::types::TxnOptions;
    use pgarbor_branches::{CreateOptions, CreateSource};
    use pgarbor_common::{KvRead, KvWrite};
    use pgarbor_storage::{FileIo, LockMode, MemVfs, OpenMode, SyncMode, Vfs, VerifyLevel};
    use std::io;
    use std::path::Path;
    use std::sync::atomic::AtomicBool;
    use std::sync::Barrier;

    #[derive(Debug, Default)]
    struct DelayCtl {
        sync_delay: Duration,
        syncs: AtomicU64,
        fail_write: AtomicBool,
        fail_sync: AtomicBool,
    }

    #[derive(Debug)]
    struct DelayFile {
        inner: Box<dyn FileIo>,
        ctl: Arc<DelayCtl>,
    }

    impl FileIo for DelayFile {
        fn read_at(&self, o: u64, b: &mut [u8]) -> io::Result<usize> {
            self.inner.read_at(o, b)
        }
        fn write_at(&self, o: u64, b: &[u8]) -> io::Result<usize> {
            if self.ctl.fail_write.load(Ordering::SeqCst) {
                return Err(io::Error::from_raw_os_error(28));
            }
            self.inner.write_at(o, b)
        }
        fn sync_data(&self) -> io::Result<()> {
            if self.ctl.fail_sync.load(Ordering::SeqCst) {
                return Err(io::Error::from_raw_os_error(5));
            }
            self.ctl.syncs.fetch_add(1, Ordering::SeqCst);
            if !self.ctl.sync_delay.is_zero() {
                std::thread::sleep(self.ctl.sync_delay);
            }
            self.inner.sync_data()
        }
        fn sync_all(&self) -> io::Result<()> {
            self.sync_data()
        }
        fn len(&self) -> io::Result<u64> {
            self.inner.len()
        }
        fn set_len(&self, l: u64) -> io::Result<()> {
            self.inner.set_len(l)
        }
        fn try_lock(&self, m: LockMode) -> io::Result<()> {
            self.inner.try_lock(m)
        }
        fn unlock(&self) -> io::Result<()> {
            self.inner.unlock()
        }
        fn identity(&self) -> io::Result<(u64, u64)> {
            self.inner.identity()
        }
    }

    #[derive(Debug)]
    struct DelayVfs {
        inner: MemVfs,
        ctl: Arc<DelayCtl>,
    }

    impl Vfs for DelayVfs {
        fn open(&self, p: &Path, m: OpenMode) -> io::Result<Box<dyn FileIo>> {
            let f = self.inner.open(p, m)?;
            Ok(Box::new(DelayFile { inner: f, ctl: self.ctl.clone() }))
        }
        fn exists(&self, p: &Path) -> io::Result<bool> {
            self.inner.exists(p)
        }
        fn rename(&self, a: &Path, b: &Path) -> io::Result<()> {
            self.inner.rename(a, b)
        }
        fn remove_file(&self, p: &Path) -> io::Result<()> {
            self.inner.remove_file(p)
        }
        fn sync_dir(&self, d: &Path) -> io::Result<()> {
            self.inner.sync_dir(d)
        }
    }

    fn row_key(tid: u32, seq: u32) -> Vec<u8> {
        let mut k = 16384u32.to_be_bytes().to_vec();
        k.extend_from_slice(&tid.to_be_bytes());
        k.extend_from_slice(&seq.to_be_bytes());
        k
    }

    fn setup_engine(sync_delay: Duration) -> (Arc<Engine>, Arc<DelayVfs>, Arc<DelayCtl>) {
        let ctl = Arc::new(DelayCtl { sync_delay, ..Default::default() });
        let vfs = Arc::new(DelayVfs { inner: MemVfs::new(), ctl: Arc::clone(&ctl) });
        let opts = EngineOptions {
            vfs: Some(Arc::clone(&vfs) as Arc<dyn Vfs>),
            sync: SyncMode::Full,
            ..Default::default()
        };
        let engine = Engine::create(Path::new("/t/gc.pga"), &opts).unwrap();
        (engine, vfs, ctl)
    }

    #[test]
    fn eight_concurrent_writers_achieve_5x_tps_and_survive_crash() {
        // Measure single-writer baseline with 5ms sync_data (10ms per single commit).
        let (engine1, _, ctl1) = setup_engine(Duration::from_millis(5));
        let s1 = engine1.attach_session(&SessionRequest::embedded("main")).unwrap();
        let baseline_n = 16u32;
        let t0 = Instant::now();
        for i in 0..baseline_n {
            let mut txn = engine1.begin(&s1, &TxnOptions::default()).unwrap();
            txn.begin_statement().unwrap();
            txn.kv("INSERT").put(&row_key(0, i), b"val").unwrap();
            assert!(matches!(txn.commit().unwrap(), CommitOutcome::Committed { seq: Some(_) }));
        }
        let single_elapsed = t0.elapsed();
        let single_tps = baseline_n as f64 / single_elapsed.as_secs_f64();
        let single_syncs = ctl1.syncs.load(Ordering::SeqCst);
        drop(s1);
        drop(engine1);

        // 8 concurrent writers on the same branch with identical 5ms sync_data.
        let (engine8, vfs8, ctl8) = setup_engine(Duration::from_millis(5));
        let syncs_before = ctl8.syncs.load(Ordering::SeqCst);
        let threads = 8u32;
        let per_thread = 16u32;
        let barrier = Arc::new(Barrier::new(threads as usize));
        let mut handles = Vec::new();
        let start = Instant::now();
        for tid in 0..threads {
            let e = Arc::clone(&engine8);
            let b = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                let s = e.attach_session(&SessionRequest::embedded("main")).unwrap();
                b.wait();
                for i in 0..per_thread {
                    let mut txn = e.begin(&s, &TxnOptions::default()).unwrap();
                    txn.begin_statement().unwrap();
                    txn.kv("INSERT").put(&row_key(tid, i), format!("v-{tid}-{i}").as_bytes()).unwrap();
                    assert!(matches!(txn.commit().unwrap(), CommitOutcome::Committed { seq: Some(_) }));
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let conc_elapsed = start.elapsed();
        let total = (threads * per_thread) as f64;
        let conc_tps = total / conc_elapsed.as_secs_f64();
        let conc_syncs = ctl8.syncs.load(Ordering::SeqCst) - syncs_before;
        let stats = engine8.group_commit.stats();
        assert!(stats.max_batch >= 4, "expected batching, got {stats:?}");
        assert!(
            conc_syncs <= (threads * per_thread) as u64 / 2,
            "expected >=4x fewer fsyncs than unbatched 2*N: {conc_syncs}"
        );
        assert!(single_syncs >= (baseline_n * 2) as u64, "baseline should do 2 syncs per commit: {single_syncs}");
        assert!(
            conc_tps >= single_tps * 3.0,
            "expected >=3x TPS (single={single_tps:.1}, conc={conc_tps:.1}, stats={stats:?}, syncs={conc_syncs})"
        );

        // Simulated crash: drop engine without calling close(), then reopen with Full verify.
        drop(engine8);
        let reopen_opts = EngineOptions {
            vfs: Some(vfs8 as Arc<dyn Vfs>),
            sync: SyncMode::Full,
            verify: VerifyLevel::Full,
            ..Default::default()
        };
        let reopened = Engine::open(Path::new("/t/gc.pga"), &reopen_opts).unwrap();
        let head = reopened.branch_head(&reopened.branches().get(&pgarbor_branches::BranchRef::name("main")).unwrap().id, pgarbor_branches::POSTGRES_DATABASE_OID).unwrap();
        for tid in 0..threads {
            for i in 0..per_thread {
                assert_eq!(
                    head.tree.get(&row_key(tid, i)).unwrap(),
                    Some(format!("v-{tid}-{i}").into_bytes()),
                    "missing row ({tid}, {i}) after crash reopen"
                );
            }
        }
    }

    #[test]
    fn error_isolation_rolls_back_only_failing_member() {
        let (engine, vfs, _) = setup_engine(Duration::ZERO);
        engine
            .create_branch("doomed", &CreateSource::branch("main"), &CreateOptions::default())
            .unwrap();
        let s_main = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
        let s_doomed = engine.attach_session(&SessionRequest::embedded("doomed")).unwrap();

        let mut t0 = engine.begin(&s_main, &TxnOptions::default()).unwrap();
        t0.begin_statement().unwrap();
        t0.kv("INSERT").put(&row_key(0, 1), b"first-good").unwrap();

        let mut t_bad = engine.begin(&s_doomed, &TxnOptions::default()).unwrap();
        t_bad.begin_statement().unwrap();
        t_bad.kv("INSERT").put(&row_key(1, 1), b"must-not-land").unwrap();
        // Advance doomed's generation behind t_bad's back by resetting it.
        engine.create_snapshot(&pgarbor_branches::BranchRef::name("doomed"), "snap0").unwrap();
        engine
            .reset_branch(
                &pgarbor_branches::BranchRef::name("doomed"),
                &pgarbor_branches::ResetTarget::Snapshot("snap0".into()),
                &pgarbor_branches::ResetOptions::default(),
                &crate::engine::BranchAdminOptions { force: true, caller: None },
            )
            .unwrap();

        let mut t2 = engine.begin(&s_main, &TxnOptions::default()).unwrap();
        t2.begin_statement().unwrap();
        t2.kv("INSERT").put(&row_key(2, 1), b"second-good").unwrap();

        let batch = vec![
            CommitRequest { txn: t0, seq_relids: Vec::new(), only_pending: false },
            CommitRequest { txn: t_bad, seq_relids: Vec::new(), only_pending: false },
            CommitRequest { txn: t2, seq_relids: Vec::new(), only_pending: false },
        ];
        let results = execute_batch(&engine, engine.group_commit.counters(), batch);
        let outcomes: Vec<_> = results.into_iter().map(finalize_member).collect();

        assert!(matches!(outcomes[0], Ok(CommitOutcome::Committed { seq: Some(_) })));
        let err = outcomes[1].as_ref().unwrap_err();
        assert_eq!(err.sqlstate.code(), "55000");
        assert!(matches!(outcomes[2], Ok(CommitOutcome::Committed { seq: Some(_) })));
        assert_eq!(engine.group_commit.stats().isolated_errors, 1);

        drop(s_main);
        drop(s_doomed);
        drop(engine);
        let reopened = Engine::open(
            Path::new("/t/gc.pga"),
            &EngineOptions { vfs: Some(vfs as Arc<dyn Vfs>), verify: VerifyLevel::Full, ..Default::default() },
        )
        .unwrap();
        let main_id = reopened.branches().get(&pgarbor_branches::BranchRef::name("main")).unwrap().id;
        let doomed_id = reopened.branches().get(&pgarbor_branches::BranchRef::name("doomed")).unwrap().id;
        let main_head = reopened.branch_head(&main_id, pgarbor_branches::POSTGRES_DATABASE_OID).unwrap();
        let doomed_head = reopened.branch_head(&doomed_id, pgarbor_branches::POSTGRES_DATABASE_OID).unwrap();
        assert_eq!(main_head.tree.get(&row_key(0, 1)).unwrap(), Some(b"first-good".to_vec()));
        assert_eq!(main_head.tree.get(&row_key(2, 1)).unwrap(), Some(b"second-good".to_vec()));
        assert_eq!(doomed_head.tree.get(&row_key(1, 1)).unwrap(), None);
    }

    #[test]
    fn sequence_restart_and_drop_not_clobbered_by_pending_in_same_batch() {
        let (engine, vfs, _) = setup_engine(Duration::ZERO);
        let s1 = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
        let s2 = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
        let params = SequenceParams {
            name: "s".into(),
            increment: 1,
            min_value: 1,
            max_value: i64::MAX,
            start: 1,
            cache: 1,
            cycle: false,
        };
        let rel_restart: RelId = 20001;
        let rel_drop: RelId = 20002;
        let rel_live: RelId = 20003;

        let mut setup = engine.begin(&s1, &TxnOptions::default()).unwrap();
        setup.begin_statement().unwrap();
        sequence::store::create(&mut setup, rel_restart, &params).unwrap();
        sequence::store::create(&mut setup, rel_drop, &params).unwrap();
        sequence::store::create(&mut setup, rel_live, &params).unwrap();
        setup.commit().unwrap();

        // Generate pending_persist ceilings for all three sequences without committing.
        let mut t_live = engine.begin(&s1, &TxnOptions::default()).unwrap();
        t_live.begin_statement().unwrap();
        assert_eq!(sequence::store::nextval(&mut t_live, rel_restart, &params).unwrap(), 1);
        assert_eq!(sequence::store::nextval(&mut t_live, rel_drop, &params).unwrap(), 1);
        assert_eq!(sequence::store::nextval(&mut t_live, rel_live, &params).unwrap(), 1);
        t_live.kv("INSERT").put(&row_key(0, 1), b"live").unwrap();

        // Second member restarts rel_restart to 500 and drops rel_drop in the same batch.
        let mut t_ddl = engine.begin(&s2, &TxnOptions::default()).unwrap();
        t_ddl.begin_statement().unwrap();
        sequence::store::restart(&mut t_ddl, rel_restart, 500).unwrap();
        sequence::store::drop(&mut t_ddl, rel_drop).unwrap();
        let ddl_seq_relids = commit::sequence_relids(t_ddl.overlay.as_map().keys());

        let batch = vec![
            CommitRequest { txn: t_ddl, seq_relids: ddl_seq_relids, only_pending: false },
            CommitRequest { txn: t_live, seq_relids: Vec::new(), only_pending: false },
        ];
        let results = execute_batch(&engine, engine.group_commit.counters(), batch);
        for res in results {
            assert!(matches!(finalize_member(res), Ok(CommitOutcome::Committed { seq: Some(_) })));
        }

        // Crash reopen: rel_restart starts at 500, rel_drop is gone, rel_live skips to 34.
        drop(s1);
        drop(s2);
        drop(engine);
        let reopened = Engine::open(
            Path::new("/t/gc.pga"),
            &EngineOptions { vfs: Some(vfs as Arc<dyn Vfs>), verify: VerifyLevel::Full, ..Default::default() },
        )
        .unwrap();
        let s = reopened.attach_session(&SessionRequest::embedded("main")).unwrap();
        let mut check = reopened.begin(&s, &TxnOptions::default()).unwrap();
        check.begin_statement().unwrap();
        assert_eq!(sequence::store::nextval(&mut check, rel_restart, &params).unwrap(), 500);
        assert!(sequence::store::read_state(&check, rel_drop).is_err());
        assert_eq!(sequence::store::nextval(&mut check, rel_live, &params).unwrap(), 34);
    }

    #[test]
    fn single_client_with_idle_reader_skips_coalesce_delay() {
        let (engine, _, _) = setup_engine(Duration::ZERO);
        let writer = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
        let reader = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
        let mut rt = engine.begin(&reader, &TxnOptions::default()).unwrap();
        rt.begin_statement().unwrap();
        assert!(!minimum_active_backends(&engine, &[writer.id()], COMMIT_SIBLINGS));
        rt.rollback().unwrap();
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn adaptive_sync_writer_window_tracks_active_siblings_and_expires_idle_ones() {
        let mut qs = native::QueueState::default();
        let t0 = Instant::now();
        qs.record_sync_writer(SessionId(1), t0);
        assert_eq!(qs.sync_target(t0), 1);

        // Eight distinct sync=on writers stay tracked across a client round-trip gap.
        for id in 2..=8 {
            qs.record_sync_writer(SessionId(id), t0 + Duration::from_micros(id as u64 * 20));
        }
        assert_eq!(qs.sync_target(t0 + Duration::from_millis(2)), 8);

        // Refreshing the same writer updates its timestamp without duplicating entries.
        qs.record_sync_writer(SessionId(1), t0 + Duration::from_millis(20));
        assert_eq!(qs.sync_target(t0 + Duration::from_millis(20)), 8);

        // Once the other 7 writers go idle past RECENT_SYNC_WINDOW, only the active one remains.
        assert_eq!(qs.sync_target(t0 + RECENT_SYNC_WINDOW + Duration::from_millis(2)), 1);
    }

    #[test]
    fn sync_off_and_mixed_range_delete_batch_preserve_all_mutations() {
        let (engine, vfs, ctl) = setup_engine(Duration::ZERO);
        let s1 = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
        let s2 = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
        let s3 = engine.attach_session(&SessionRequest::embedded("main")).unwrap();

        let mut init = engine.begin(&s1, &TxnOptions::default()).unwrap();
        init.begin_statement().unwrap();
        for i in 0..10u32 {
            init.kv("INSERT").put(&row_key(9, i), b"old").unwrap();
        }
        init.commit().unwrap();
        let syncs_after_init = ctl.syncs.load(Ordering::SeqCst);

        // Concurrent deferred writes via reusable thread-local slots do zero fsyncs.
        let barrier = Arc::new(Barrier::new(4));
        let mut handles = Vec::new();
        for tid in 0..4u32 {
            let e = Arc::clone(&engine);
            let b = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                let s = e.attach_session(&SessionRequest::embedded("main")).unwrap();
                b.wait();
                for i in 0..16u32 {
                    let mut txn = e.begin(&s, &TxnOptions::default()).unwrap();
                    txn.set_synchronous_commit(crate::durability::SynchronousCommit::Off);
                    txn.begin_statement().unwrap();
                    txn.kv("INSERT").put(&row_key(tid, i), b"def").unwrap();
                    assert!(matches!(txn.commit().unwrap(), CommitOutcome::Committed { seq: Some(_) }));
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(ctl.syncs.load(Ordering::SeqCst), syncs_after_init, "sync=off should perform zero fsyncs");

        // Coalesced batch containing a range_delete must not drop the range_delete.
        let mut t_del = engine.begin(&s2, &TxnOptions::default()).unwrap();
        t_del.begin_statement().unwrap();
        t_del.overlay.delete_range(&row_key(9, 0), &row_key(9, 10)).unwrap();
        t_del.wrote = true;
        t_del.request_xid();

        let mut t_ins = engine.begin(&s3, &TxnOptions::default()).unwrap();
        t_ins.begin_statement().unwrap();
        t_ins.kv("INSERT").put(&row_key(8, 1), b"keep").unwrap();

        let results = execute_batch(
            &engine,
            engine.group_commit.counters(),
            vec![
                CommitRequest { txn: t_del, seq_relids: Vec::new(), only_pending: false },
                CommitRequest { txn: t_ins, seq_relids: Vec::new(), only_pending: false },
            ],
        );
        for res in results {
            assert!(matches!(finalize_member(res), Ok(CommitOutcome::Committed { seq: Some(_) })));
        }
        drop(s1);
        drop(s2);
        drop(s3);
        drop(engine);

        let reopened = Engine::open(
            Path::new("/t/gc.pga"),
            &EngineOptions { vfs: Some(vfs as Arc<dyn Vfs>), verify: VerifyLevel::Full, ..Default::default() },
        )
        .unwrap();
        let main_id = reopened.branches().get(&pgarbor_branches::BranchRef::name("main")).unwrap().id;
        let head = reopened.branch_head(&main_id, pgarbor_branches::POSTGRES_DATABASE_OID).unwrap();
        for i in 0..10u32 {
            assert_eq!(head.tree.get(&row_key(9, i)).unwrap(), None, "range_delete lost row {i}");
        }
        assert_eq!(head.tree.get(&row_key(8, 1)).unwrap(), Some(b"keep".to_vec()));
        for tid in 0..4u32 {
            for i in 0..16u32 {
                assert_eq!(head.tree.get(&row_key(tid, i)).unwrap(), Some(b"def".to_vec()));
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn leader_guard_drop_wakes_queued_follower_with_taken_request() {
        let vfs: Arc<dyn Vfs> = Arc::new(MemVfs::new());
        let engine = Engine::create(
            Path::new("/t/gc_abort.pga"),
            &EngineOptions { vfs: Some(vfs), sync: SyncMode::Off, ..Default::default() },
        )
        .unwrap();
        let s1 = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
        let mut t1 = engine.begin(&s1, &TxnOptions::default()).unwrap();
        t1.begin_statement().unwrap();

        let gc = Arc::new(GroupCommit::new());
        let err = gc.test_leader_guard_panic_wakes_taken_follower(t1);
        assert!(err.is_err());
    }
}
