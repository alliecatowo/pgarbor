use super::*;

impl Txn {
    /// After locking a relation, check that the statement can still use its
    /// snapshot. A rewrite needs a fresh scan. A writer only needs a current
    /// catalog binding, even when unrelated data changed on this branch: with `keys`, only a
    /// committed change of one of them counts.
    pub fn snapshot_matches_head(&self, keys: Option<&[&[u8]]>) -> Result<bool> {
        let Some(snapshot) = self.snapshot.as_ref() else { return Ok(true) };
        let cur_snap = self.engine.container().snapshot();
        if cur_snap.commit_seq() == snapshot.commit_seq {
            return Ok(true);
        }
        let head = fresh_head_on(self, cur_snap)?;
        if head.snapshot.commit_seq() == snapshot.commit_seq {
            return Ok(true);
        }
        let Some(keys) = keys else { return Ok(false) };
        for key in keys {
            if base_get(&head.tree, head.shared.as_ref(), key)? != snapshot.base_get(key)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Whether the snapshot may move to a later commit within the current statement. In a REPEATABLE
    /// READ transaction only its first statement has shown nobody the snapshot yet.
    pub fn may_renew_snapshot(&self) -> bool {
        self.isolation.uses_statement_snapshot() || (self.isolation == IsolationLevel::RepeatableRead && self.statements <= 1)
    }

    /// Move the snapshot of a statement that locked a table before reading it to the latest commit, so
    /// that it sees the rows committed while it waited. The caller has checked that its catalog did
    /// not change, and [`Txn::may_renew_snapshot`].
    pub fn renew_statement_snapshot(&mut self) -> Result<()> {
        if self.snapshot.is_none() {
            return Ok(());
        }
        let (snapshot, xids) = self.paired_snapshot(&mut || {})?;
        self.snapshot = Some(snapshot);
        self.xid_snapshot = Some(xids);
        Ok(())
    }

    /// Start of a statement run by a routine that is not read-only: under READ COMMITTED it reads what is
    /// committed now (PG `_SPI_execute_plan` takes a snapshot for each). Returns the snapshot of the calling
    /// statement for [`Txn::pop_statement_snapshot`], `None` when that one is still the latest.
    pub fn push_statement_snapshot(&mut self) -> Result<Option<OuterSnapshot>> {
        self.check_not_failed()?;
        if !self.isolation.uses_statement_snapshot() || self.snapshot.is_none() {
            return Ok(None);
        }
        let head = fresh_head(self)?;
        let seq = head.snapshot.commit_seq();
        if self.snapshot.as_ref().is_some_and(|s| s.commit_seq == seq) {
            return Ok(None);
        }
        // What the session publishes stays the calling statement's snapshot, which is the older one.
        let (latest, xids) = self.paired_snapshot(&mut || {})?;
        let outer = self.snapshot.replace(latest);
        let outer_xids = self.xid_snapshot.replace(xids);
        Ok(outer.map(|snapshot| OuterSnapshot { txn: self.id, snapshot, xids: outer_xids }))
    }

    /// The statement [`Txn::push_statement_snapshot`] started is over. Nothing goes back once the routine has
    /// ended the transaction the snapshot belonged to.
    ///
    /// A transaction that has written one of the catalog's version `catalog_keys` goes on reading the catalog as
    /// of now: its changes were made to that one. Beside the older catalog of `outer` they would pass for the
    /// whole catalog of their version, without what others had committed in between.
    pub fn pop_statement_snapshot(&mut self, outer: OuterSnapshot, catalog_keys: &[&[u8]]) -> Result<()> {
        if outer.txn != self.id || self.snapshot.is_none() {
            return Ok(());
        }
        self.snapshot = Some(outer.snapshot);
        self.xid_snapshot = outer.xids;
        if catalog_keys.iter().any(|key| self.has_written_key(key)) {
            self.renew_catalog()?;
        }
        Ok(())
    }

    /// How many writes this transaction has made so far, rolled-back ones included.
    pub fn writes_so_far(&self) -> u64 {
        self.overlay.writes
    }

    /// Whether the rows of `relid` in this transaction's snapshot are those of the latest commit.
    pub fn relation_matches_head(&self, relid: RelId) -> Result<bool> {
        let Some(snapshot) = self.snapshot.as_ref() else { return Ok(true) };
        let head = fresh_head(self)?;
        if head.snapshot.commit_seq() == snapshot.commit_seq {
            return Ok(true);
        }
        let lower = relid.to_be_bytes();
        let next = relid.checked_add(1).map(RelId::to_be_bytes);
        let upper = || next.as_ref().map_or(Bound::Unbounded, |next| Bound::Excluded(&next[..]));
        let mut old = snapshot.tree.scan(Bound::Included(&lower[..]), upper())?;
        let mut new = head.tree.scan(Bound::Included(&lower[..]), upper())?;
        loop {
            match (old.next().transpose()?, new.next().transpose()?) {
                (None, None) => return Ok(true),
                (a, b) if a == b => {}
                _ => return Ok(false),
            }
        }
    }

    /// Point reads and scans at the latest committed data (still merged with this transaction's
    /// writes) until [`Txn::end_latest_read`] gets the returned snapshot back. For referential
    /// integrity queries, which must see rows committed after the statement or transaction
    /// snapshot. No row locks or writes may happen in between.
    pub fn begin_latest_read(&mut self) -> Result<Option<TxnSnapshot>> {
        if self.snapshot.is_none() {
            return Ok(None);
        }
        let head = fresh_head(self)?;
        let latest = TxnSnapshot {
            tree: head.tree,
            shared: head.shared,
            commit_seq: head.snapshot.commit_seq(),
            later: None,
            pin: head.pin,
        };
        Ok(self.snapshot.replace(latest))
    }

    /// Restore the snapshot [`Txn::begin_latest_read`] replaced.
    pub fn end_latest_read(&mut self, prior: TxnSnapshot) {
        self.snapshot = Some(prior);
    }

    /// Whether `key` was written for this transaction's reads alone.
    pub fn is_private(&self, key: &[u8]) -> bool {
        self.overlay.is_private(key)
    }

    /// Up to `limit` pairs of the latest committed data merged with this transaction's writes,
    /// whatever the statement snapshot is.
    pub fn scan_latest(
        &self,
        lower: std::ops::Bound<&[u8]>,
        upper: std::ops::Bound<&[u8]>,
        limit: usize,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let head = fresh_head(self)?;
        let base = base_scan(&head.tree, head.shared.as_ref(), lower, upper)?;
        crate::overlay::merge_scan(base, &self.overlay, lower, upper)?.take(limit).collect()
    }

    /// Lock a data-tree key (module docs).
    pub fn lock_key(&mut self, key: &[u8], mode: LockMode, policy: WaitPolicy) -> Result<LockOutcome> {
        let already_held = self.held_keys.get(key).is_some_and(|h| strength(h.mode) >= strength(mode));
        if !already_held {
            let subxact = self.current_subxact();
            let tag = self.key_tag(key);
            let scope = LockScope::Transaction { txn: self.id, subxact };
            let res = self.engine.locks().acquire(&self.session, scope, &tag, mode, policy, &self.limits)?;
            if res == AcquireResult::NotAvailable {
                return Ok(LockOutcome::NotAvailable);
            }
            let new = self.held_keys.insert(key.to_vec(), HeldKey { mode, subxact }).is_none();
            if let Some(spec) = self.speculative.last_mut().filter(|_| new) {
                spec.keys.push(key.to_vec());
                let token = spec.token.clone();
                self.engine.speculative.key_taken(tag, self.id, token);
            }
        }
        let snap_seq = match self.snapshot.as_ref() {
            Some(snap) => snap.commit_seq,
            None => return Ok(LockOutcome::Unchanged),
        };
        // Read the head AFTER the grant so a just-committed holder's change is visible.
        let cur_snap = self.engine.container().snapshot();
        if cur_snap.commit_seq() == snap_seq {
            return Ok(LockOutcome::Unchanged);
        }
        let head = fresh_head_on(self, cur_snap)?;
        let Some(snap) = self.snapshot.as_ref() else {
            return Ok(LockOutcome::Unchanged);
        };
        if head.snapshot.commit_seq() == snap.commit_seq {
            return Ok(LockOutcome::Unchanged);
        }
        let latest = base_get(&head.tree, head.shared.as_ref(), key)?;
        let mine = snap.base_get(key)?;
        if latest == mine {
            Ok(LockOutcome::Unchanged)
        } else {
            Ok(LockOutcome::Changed(latest))
        }
    }

    /// Whether this transaction already holds a lock on `key`.
    pub fn holds_key(&self, key: &[u8]) -> bool {
        self.held_keys.contains_key(key)
    }

    /// Give up the lock on `key` before the end of the transaction. Only for locks that protect
    /// nothing this transaction has read or written yet.
    pub fn release_key(&mut self, key: &[u8]) -> Result<()> {
        let Some(held) = self.held_keys.remove(key) else { return Ok(()) };
        let scope = LockScope::Transaction { txn: self.id, subxact: held.subxact };
        self.engine.locks().release_one(self.session.id, scope, &self.key_tag(key), held.mode)?;
        Ok(())
    }

    /// Wait until no other transaction holds a write lock on `key`, keeping no lock on it. False when
    /// `policy` does not block and a writer holds it.
    pub fn wait_for_key(&mut self, key: &[u8], policy: WaitPolicy) -> Result<bool> {
        if self.holds_key(key) {
            return Ok(true);
        }
        let tag = self.key_tag(key);
        let scope = LockScope::Transaction { txn: self.id, subxact: self.current_subxact() };
        let locks = self.engine.locks();
        if locks.acquire(&self.session, scope, &tag, LockMode::ForShare, policy, &self.limits)? == AcquireResult::NotAvailable {
            return Ok(false);
        }
        locks.release_one(self.session.id, scope, &tag, LockMode::ForShare)?;
        Ok(true)
    }

    /// Before an in-place update of the catalog row stored under `key` (PG `heap_inplace_lock`): wait
    /// for a transaction that is updating or locking that row, so that its version is the one
    /// updated. An autovacuum worker does not wait; false tells it to leave the row alone.
    pub fn wait_for_inplace_update(&mut self, key: &[u8]) -> Result<bool> {
        let policy = if self.session.autovacuum { WaitPolicy::SkipLocked } else { WaitPolicy::Block };
        self.wait_for_key(key, policy)
    }

    /// Show `value` to other transactions under `key` as this one's uncommitted `item`, until the
    /// transaction ends or the current subtransaction is rolled back.
    pub fn announce(&mut self, key: &[u8], item: u64, value: Vec<u8>) {
        let tag = self.key_tag(key);
        self.announced_keys.insert(tag.clone());
        self.engine.announcements.add(tag, self.id, self.current_subxact(), item, value);
    }

    /// What other unfinished transactions [announced](Txn::announce) under `key`, as `(item, value)`.
    pub fn announced_by_others(&self, key: &[u8]) -> Vec<(u64, std::sync::Arc<[u8]>)> {
        self.engine.announcements.others(&self.key_tag(key), self.id)
    }

    /// Withdraw the announcements of subtransaction `from` and later ones.
    pub(crate) fn forget_announced(&self, from: SubXactId) {
        for tag in &self.announced_keys {
            self.engine.announcements.forget(tag, self.id, from);
        }
    }

    pub(crate) fn key_tag(&self, key: &[u8]) -> LockTag {
        // A shared row is one object for every database: lock it under one tag.
        let database = if shared_keys::is_shared_key(key) { shared_keys::SHARED_DATABASE_OID } else { self.database };
        LockTag::Key { branch: self.branch, database, key: key.to_vec() }
    }

    /// Lock for UPDATE/DELETE with isolation-dependent conflict handling (module docs).
    pub fn lock_key_for_write(&mut self, key: &[u8]) -> Result<LockOutcome> {
        let outcome = self.lock_key(key, LockMode::ForUpdate, WaitPolicy::Block)?;
        if !self.isolation.uses_statement_snapshot()
            && let LockOutcome::Changed(latest) = &outcome {
                return Err(if latest.is_some() {
                    error::serialization_concurrent_update()
                } else {
                    error::serialization_concurrent_delete()
                });
            }
        Ok(outcome)
    }

    /// Table-level lock (DML takes RowExclusive/AccessShare, DDL AccessExclusive, LOCK TABLE any):
    /// `LockTag::Relation{branch, database, relid}` with scope Transaction{id, current_subxact}.
    pub fn lock_relation(&mut self, relid: RelId, mode: LockMode, policy: WaitPolicy) -> Result<AcquireResult> {
        let tag = LockTag::Relation { branch: self.branch, database: self.database, relid };
        let scope = LockScope::Transaction { txn: self.id, subxact: self.current_subxact() };
        let granted = self.engine.locks().acquire(&self.session, scope, &tag, mode, policy, &self.limits)?;
        self.relation_locks_taken += u64::from(granted == AcquireResult::Acquired { newly: true });
        Ok(granted)
    }

    /// How many table locks the transaction has newly taken. PostgreSQL reads what other sessions did to
    /// definitions when it takes one.
    pub fn relation_locks_taken(&self) -> u64 {
        self.relation_locks_taken
    }

    /// Give back one `lock_relation` grant taken in the current subtransaction, for a momentary
    /// lock. Locks the transaction already held stay: each acquisition is counted.
    pub fn unlock_relation(&mut self, relid: RelId, mode: LockMode) -> Result<()> {
        let tag = LockTag::Relation { branch: self.branch, database: self.database, relid };
        let scope = LockScope::Transaction { txn: self.id, subxact: self.current_subxact() };
        self.engine.locks().release_one(self.session.id, scope, &tag, mode)?;
        Ok(())
    }

    /// `lock_relation` owned by the session, so it outlives commits (PG `LockRelationIdForSession`).
    /// The caller gives it back with `unlock_relation_session`, on failure too.
    pub fn lock_relation_session(&mut self, relid: RelId, mode: LockMode, policy: WaitPolicy) -> Result<AcquireResult> {
        let tag = LockTag::Relation { branch: self.branch, database: self.database, relid };
        self.engine.locks().acquire(&self.session, LockScope::Session, &tag, mode, policy, &self.limits)
    }

    pub fn unlock_relation_session(&mut self, relid: RelId, mode: LockMode) -> Result<()> {
        let tag = LockTag::Relation { branch: self.branch, database: self.database, relid };
        self.engine.locks().release_one(self.session.id, LockScope::Session, &tag, mode)?;
        Ok(())
    }

    /// Clear unused session CACHE entries for any sequence modified in this transaction (so an
    /// aborted `ALTER SEQUENCE ... RESTART` cannot leave its uncommitted cached values behind).
    fn clear_modified_sequence_cache(&self) {
        let relids = crate::commit::sequence_relids(self.overlay.as_map().keys());
        if relids.is_empty() {
            return;
        }
        let mut seqs = self.session.sequences.lock().unwrap_or_else(|e| e.into_inner());
        for relid in relids {
            let skey = (self.database, relid);
            seqs.cached.remove(&skey);
            seqs.cached_at.remove(&skey);
        }
    }

    /// ROLLBACK (also of a Failed txn, and the implicit rollback of a failed implicit txn):
    /// `release_all()`, mark finished, session activity `xact_start_us = None`, `txn = None`,
    /// `backend_xid = None`. Sequence state is not touched (non-transactional), except clearing
    /// cached values populated from sequences modified inside this aborted transaction.
    pub fn rollback(mut self) -> Result<()> {
        crate::ssi::finish_txn(&self, false);
        self.record_rolled_back();
        self.clear_modified_sequence_cache();
        let res = self.release_all();
        self.clear_activity();
        res
    }

    /// This transaction keeps no dead row from VACUUM any more (PG `ProcArrayEndTransaction`). That comes
    /// before its counts are told: the autovacuum they call for would still find it running.
    pub(crate) fn stop_needing_rows(&self) {
        self.stop_running();
        self.session.update_activity(|a| a.backend_xid = None);
        self.engine.logical_slots().notify_writer_finished();
    }

    /// Discard the overlay and release all transaction-scope locks (`locks.release_txn`).
    /// Idempotent; sets `finished = true`. Used by rollback, commit (after durability) and Drop.
    pub fn release_all(&mut self) -> Result<()> {
        if !self.versions_finished {
            self.finish_versions(None);
        }
        self.overlay.clear();
        self.guarded.clear();
        self.savepoints.clear();
        for spec in std::mem::take(&mut self.speculative) {
            for key in &spec.keys {
                let tag = self.key_tag(key);
                self.engine.speculative.forget_key(&tag, self.id);
            }
        }
        self.held_keys.clear();
        // Before the locks go: a waiter must not see the announcements of an ended transaction.
        self.forget_announced(SubXactId::TOP);
        self.announced_keys.clear();
        self.stop_needing_rows();
        // A commit has flushed its counts already: these are those of a transaction that did not commit.
        self.stats.finish(false);
        // In this order: an importer that still finds the snapshot registers while the changes are kept.
        self.engine.exported.forget(self.id);
        self.engine.storage_changes.remove_reader(self.id);
        let res = self.engine.locks().release_txn(self.session.id, self.id);
        self.engine.sessions().reopen(self.id);
        self.finished = true;
        res
    }
}

/// Fresh branch head with the generation guard (module docs).
pub(super) fn fresh_head(txn: &Txn) -> Result<crate::engine::BranchHead> {
    let head = txn.engine.branch_head(&txn.branch, txn.database)?;
    if !head.record.is_active() || head.record.generation != txn.generation {
        return Err(error::branch_changed_under_transaction(&txn.branch_name));
    }
    Ok(head)
}

fn fresh_head_on(txn: &Txn, snapshot: pgarbor_storage::Snapshot) -> Result<crate::engine::BranchHead> {
    let head = txn.engine.branch_head_on(snapshot, &txn.branch, txn.database)?;
    if !head.record.is_active() || head.record.generation != txn.generation {
        return Err(error::branch_changed_under_transaction(&txn.branch_name));
    }
    Ok(head)
}

/// Row-lock strength order: ForKeyShare < ForShare < ForNoKeyUpdate < ForUpdate. Table-level modes
/// never reach a key lock (the manager rejects them); they rank 0.
pub(crate) fn strength(mode: LockMode) -> u8 {
    match mode {
        LockMode::ForKeyShare => 1,
        LockMode::ForShare => 2,
        LockMode::ForNoKeyUpdate => 3,
        LockMode::ForUpdate => 4,
        _ => 0,
    }
}

pub(super) fn now_unix_us() -> u64 {
    pgarbor_common::time::SystemTime::now()
        .duration_since(pgarbor_common::time::UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0)
}

impl Drop for Txn {
    /// A transaction dropped without commit/rollback is rolled back (connection loss, panic
    /// unwinding in the caller). Errors are ignored.
    fn drop(&mut self) {
        // One that `COMMIT PREPARED` rebuilt and could not use leaves its locks to the prepared one.
        if !self.finished && self.prepared_gid.is_none() {
            crate::ssi::finish_txn(&*self, false);
            self.record_rolled_back();
            self.clear_modified_sequence_cache();
            let _ = self.release_all();
            self.clear_activity();
        }
    }
}
