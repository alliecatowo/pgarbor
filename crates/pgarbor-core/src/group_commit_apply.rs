//! Overlay application helpers for `execute_batch` (fast path, coalesced groups, and singletons).
use super::batch::BatchState;
use super::{
    CommitRequest, GroupCommitCounters, MAX_COALESCED_KEY_LEN, OWN_STATS_STAMP_KEY,
};
use crate::commit::{self, apply_commit_with_pending};
use crate::engine::Engine;
use crate::error;
use pgarbor_branches::{directory, ops, OpCtx};
use pgarbor_common::{BranchId, Oid, RelId, Result};
use pgarbor_storage::{WriteBatch, WriteTxn};
use std::collections::BTreeMap;

pub(super) struct PlainSameScopeScan {
    pub(super) all_plain_same_scope: bool,
    pub(super) has_shared: bool,
    pub(super) has_stats_row: bool,
    pub(super) has_own_stats: bool,
}

/// Inspect each member's overlay keys in a single pass. When a batch of 2+ members contains only
/// plain overlays on the same `(branch, database)` with no `only_pending`, `guarded`,
/// `database_ops`, `prepared_gid`, `range_deletes`, `sorted_runs`, or oversized keys, skip all
/// per-group/per-scope BTreeMap allocations and merge directly into one CoW apply.
pub(super) fn scan_all_plain_same_scope(batch: &[CommitRequest]) -> PlainSameScopeScan {
    let first_scope = (batch[0].txn.branch, batch[0].txn.database);
    let mut all_plain_same_scope = batch.len() >= 2;
    let mut batch_has_shared = false;
    let mut batch_has_stats_row = false;
    let mut batch_has_own_stats = false;
    if all_plain_same_scope {
        for item in batch {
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
    PlainSameScopeScan {
        all_plain_same_scope,
        has_shared: batch_has_shared,
        has_stats_row: batch_has_stats_row,
        has_own_stats: batch_has_own_stats,
    }
}

/// Fast path when every member in a 2+ batch is a plain overlay on the same `(branch, database)`.
pub(super) fn apply_plain_same_scope(
    engine: &Engine,
    counters: &GroupCommitCounters,
    batch: &mut [CommitRequest],
    w: &mut WriteTxn<'_>,
    state: &mut BatchState,
    scan: &PlainSameScopeScan,
) {
    let len = batch.len();
    let (branch, db) = (batch[0].txn.branch, batch[0].txn.database);
    let batch_has_shared = scan.has_shared;
    let batch_has_stats_row = scan.has_stats_row;
    let batch_has_own_stats = scan.has_own_stats;
    let commit_seq = state.commit_seq;
    let cp = w.checkpoint();
    let dir = w.directory_root();
    let rec = match directory::load_record(&w.tree(dir), &branch) {
        Ok(Some(rec)) => Some(rec),
        Ok(None) => {
            let err = pgarbor_branches::error::branch_id_not_found(&branch);
            for slot in &mut state.outcomes {
                *slot = Some(Err(err.clone()));
                counters.record_isolated_error();
            }
            None
        }
        Err(e) => {
            for slot in &mut state.outcomes {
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
                    for slot in &mut state.outcomes {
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
                    state.outcomes[idx] = Some(Err(error::branch_changed_under_transaction(&item.txn.branch_name)));
                    counters.record_isolated_error();
                    continue;
                }
                if old_root.is_none() {
                    state.outcomes[idx] = Some(Err(error::database_not_in_branch(db, &item.txn.branch_name)));
                    counters.record_isolated_error();
                    continue;
                }
                let saved = match item.txn.save_slot_counters() {
                    Ok(saved) => saved,
                    Err(e) => {
                        state.outcomes[idx] = Some(Err(e));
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
                            state.saved_slots[idx] = saved;
                            for &relid in &batch[idx].seq_relids {
                                state.written_seq_keys.insert((branch, db, relid));
                            }
                        }
                        state.touched_scopes.insert((branch, db), ok_gen);
                        state.wrote_any = true;
                    }
                    Err(e) => {
                        w.rollback_to(cp);
                        for idx in valid_indices {
                            state.outcomes[idx] = Some(Err(e.clone()));
                            counters.record_isolated_error();
                        }
                    }
                }
            }
        }
    }
}

/// Group fast-path members (non-empty plain overlays with no guarded writes, DB ops, or prepared
/// GIDs) by `(branch, database)` so concurrent commits in a batch share ONE CoW B-tree traversal
/// instead of duplicating root-to-leaf pages per member.
pub(super) fn apply_coalesced_groups(
    counters: &GroupCommitCounters,
    batch: &mut [CommitRequest],
    w: &mut WriteTxn<'_>,
    state: &mut BatchState,
    handled: &mut [bool],
) {
    let commit_seq = state.commit_seq;
    let mut coalesced_groups: BTreeMap<(BranchId, Oid), Vec<usize>> = BTreeMap::new();
    for (i, item) in batch.iter().enumerate() {
        if item.only_pending {
            state
                .only_pending_indices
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
                    state.outcomes[idx] = Some(Err(err.clone()));
                    counters.record_isolated_error();
                }
                continue;
            }
            Err(e) => {
                for idx in indices {
                    state.outcomes[idx] = Some(Err(e.clone()));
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
                        state.outcomes[idx] = Some(Err(err.clone()));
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
                state.outcomes[idx] = Some(Err(error::branch_changed_under_transaction(&item.txn.branch_name)));
                counters.record_isolated_error();
                continue;
            }
            if old_root.is_none() {
                state.outcomes[idx] = Some(Err(error::database_not_in_branch(db, &item.txn.branch_name)));
                counters.record_isolated_error();
                continue;
            }
            let saved = match item.txn.save_slot_counters() {
                Ok(saved) => saved,
                Err(e) => {
                    state.outcomes[idx] = Some(Err(e));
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
                    state.saved_slots[idx] = saved;
                    for &relid in &batch[idx].seq_relids {
                        state.written_seq_keys.insert((branch, db, relid));
                    }
                }
                state.touched_scopes.insert((branch, db), ok_gen);
                state.wrote_any = true;
            }
            Err(e) => {
                // Overlays were moved out via `take_committed_parts()` (zero-copy fast path);
                // roll back this group's checkpoint and report the error to its valid members.
                w.rollback_to(cp);
                for idx in valid_indices {
                    state.outcomes[idx] = Some(Err(e.clone()));
                    counters.record_isolated_error();
                }
            }
        }
    }
}

/// Apply every batch member not already handled by the same-scope fast path or coalesced groups.
pub(super) fn apply_remaining_members(
    engine: &Engine,
    counters: &GroupCommitCounters,
    batch: &mut [CommitRequest],
    w: &mut WriteTxn<'_>,
    state: &mut BatchState,
    handled: &[bool],
) {
    let commit_seq = state.commit_seq;
    for (i, item) in batch.iter_mut().enumerate() {
        if handled[i] {
            continue;
        }
        if item.only_pending {
            state.only_pending_indices.entry((item.txn.branch, item.txn.database)).or_default().push(i);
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
                apply_commit_with_pending(&item.txn, &[], w)?;
                Ok(saved)
            })
        };
        match applied {
            Ok(saved) => {
                // Freeze this member's pages so subsequent members cannot overwrite or reuse them
                // in place when applying CoW updates to the same branch tree(s).
                w.freeze_private();
                item.txn.session.update_activity(|a| a.xid_commit_seq = Some(commit_seq));
                state.saved_slots[i] = saved;
                state.touched_scopes.insert((item.txn.branch, item.txn.database), item.txn.generation);
                for &relid in &item.seq_relids {
                    state.written_seq_keys.insert((item.txn.branch, item.txn.database, relid));
                }
                state.wrote_any = true;
            }
            Err(e) => {
                // Roll back only member `i`, leaving earlier frozen members completely intact.
                w.rollback_to(cp);
                state.outcomes[i] = Some(Err(e));
                counters.record_isolated_error();
            }
        }
    }
}
