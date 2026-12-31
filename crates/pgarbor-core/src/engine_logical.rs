use super::*;

impl Engine {
    /// Flush deferred commits if a `CHECKPOINT` statement incremented `stats.server().checkpoints`,
    /// and publish any newly committed in-executor logical change records.
    pub fn flush_checkpoint_if_needed(&self) -> Result<()> {
        let cur = self.stats.server().checkpoints() as u64;
        let last = self.last_flushed_checkpoint.load(Ordering::Acquire);
        if cur != last {
            self.container.flush_durable()?;
            self.last_flushed_checkpoint.store(cur, Ordering::Release);
        }
        if self.has_logical_slots() {
            self.flush_logical_committed_checked()?;
            self.prune_logical_change_log();
        }
        Ok(())
    }

    /// Evict logical change records at or before each active slot's `restart_lsn`,
    /// or all records for scopes with no non-invalidated slots.
    pub fn prune_logical_change_log(&self) -> usize {
        let mut evicted = 0usize;
        for (branch, database) in self.logical_change_log.scopes() {
            let cutoff = self.logical_slots.min_restart_lsn(branch, database).unwrap_or(u64::MAX);
            evicted = evicted.saturating_add(self.logical_change_log.truncate_before(branch, database, cutoff));
        }
        evicted
    }

    pub(super) fn invalidate_logical_branch(&self, branch: BranchId, cause: crate::logical_slots::SlotInvalidationCause) {
        if !self.logical_slots.invalidate_branch(branch, cause, &self.logical_change_log).is_empty() {
            self.logical_wake.notify_all();
        }
    }

    /// Shared per-engine logical change log used by executor capture and walsenders.
    pub fn logical_change_log(&self) -> &crate::logical_changes::LogicalChangeLog { &self.logical_change_log }
    pub fn logical_slots(&self) -> &crate::logical_slots::LogicalSlotManager { &self.logical_slots }
    pub fn walsenders(&self) -> &crate::walsender::WalsenderRegistry { &self.walsenders }
    pub fn has_logical_slots(&self) -> bool { self.logical_slots.has_slots() }
    pub fn logical_wake_seq(&self) -> u64 { self.logical_wake.seq() }
    pub fn notify_logical_waiters(&self) { self.logical_wake.notify_all(); }

    /// Wait up to `timeout` for a logical commit or shutdown notification.
    pub fn wait_for_logical_event(&self, seen_seq: u64, timeout: std::time::Duration) -> u64 {
        self.logical_wake.wait(seen_seq, timeout)
    }

    /// Record an in-executor logical change event for transaction `xid`.
    /// No-op when zero logical slots exist.
    pub fn record_logical_change(
        &self,
        _session_id: SessionId,
        branch: BranchId,
        database: Oid,
        xid: u64,
        relation: Option<crate::logical_changes::LogicalRelation>,
        kind: crate::logical_changes::LogicalChangeKind,
    ) {
        if !self.has_logical_slots() {
            return;
        }
        let mut pending = self.logical_pending.lock().unwrap_or_else(|e| e.into_inner());
        let entry = pending.entry(xid).or_insert_with(|| PendingLogicalTxn {
            xid,
            recorder: crate::logical_changes::LogicalChangeRecorder::new(
                crate::logical_changes::WalLevel::Logical,
                branch,
                database,
                xid,
            ),
        });
        use crate::logical_changes::LogicalChangeKind as Lck;
        match kind {
            Lck::Insert { rel_id, new_tuple } => entry.recorder.record_insert(relation, rel_id, new_tuple),
            Lck::Update { rel_id, old_key, old_tuple, new_tuple } => {
                entry.recorder.record_update(relation, rel_id, old_key, old_tuple, new_tuple);
            }
            Lck::Delete { rel_id, old_key, old_tuple } => entry.recorder.record_delete(relation, rel_id, old_key, old_tuple),
            Lck::Truncate { rel_ids, cascade, restart_identity } => {
                entry.recorder.record_truncate(relation.into_iter().collect(), rel_ids, cascade, restart_identity);
            }
            Lck::Relation(rel) => { entry.recorder.record_relation(rel); }
            Lck::Message { transactional, prefix, content } => entry.recorder.record_message(transactional, prefix, content),
            Lck::Origin(meta) => entry.recorder.set_origin(Some(meta)),
        }
    }

    /// Discard buffered logical changes for an aborted transaction.
    pub fn discard_logical_txn(&self, xid: u64) {
        self.logical_pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&xid);
        self.logical_committed.lock().unwrap_or_else(|e| e.into_inner()).remove(&xid);
    }

    /// Record an explicitly committed transaction id and its real commit sequence for logical log flushing.
    pub fn record_logical_committed(&self, xid: u64, commit_seq: pgarbor_common::CommitSeq) {
        if !self.has_logical_slots() { self.discard_logical_txn(xid); return; }
        let pending = self.logical_pending.lock().unwrap_or_else(|e| e.into_inner());
        if !pending.contains_key(&xid) { self.logical_committed.lock().unwrap_or_else(|e| e.into_inner()).remove(&xid); return; }
        let mut c = self.logical_committed.lock().unwrap_or_else(|e| e.into_inner());
        let eff = c.get(&xid).map_or(commit_seq, |&(r, _)| r); c.insert(xid, (eff, true));
    }
    /// Seal and append all buffered logical transactions that have durably committed,
    /// and discard any that rolled back. Safe to call repeatedly (idempotent).
    pub fn flush_logical_committed(&self) { let _ = self.flush_logical_committed_checked(); }
    pub(crate) fn flush_logical_committed_checked(&self) -> Result<()> {
        let _flush_guard = self.logical_flush_mu.lock().unwrap_or_else(|e| e.into_inner());
        let mut ready: Vec<(PendingLogicalTxn, pgarbor_common::CommitSeq)> = Vec::new();
        {
            let mut pending = self.logical_pending.lock().unwrap_or_else(|e| e.into_inner());
            if pending.is_empty() { return Ok(()); }
            let mut explicit = self.logical_committed.lock().unwrap_or_else(|e| e.into_inner());
            let aborted_xids: Vec<u64> = pending.keys().copied().filter(|&x| self.aborted.contains(x)).collect();
            for xid in aborted_xids { pending.remove(&xid); explicit.remove(&xid); }
            explicit.retain(|x, _| pending.contains_key(x));
            let min_inflight = explicit.values().filter(|&&(_, done)| !done).map(|&(s, _)| s).min();
            let mut committed_xids: Vec<_> = pending.keys().copied().filter_map(|x| {
                let &(seq, true) = explicit.get(&x)? else { return None; }; min_inflight.is_none_or(|m| seq < m).then_some((seq, x))
            }).collect();
            drop(explicit); committed_xids.sort_unstable();
            for (seq, xid) in committed_xids { if let Some(entry) = pending.remove(&xid) { ready.push((entry, seq)); } }
        }
        if ready.is_empty() { return Ok(()); }
        let commit_time_us = crate::logical_changes::unix_ms_to_pg_us(now_unix_ms());
        let (mut appended, mut first_err, mut retry) = (false, None, Vec::new());
        for (entry, seq) in ready {
            let xid = entry.xid;
            let Some(record) = entry.recorder.clone().finish_commit(seq, commit_time_us) else {
                self.logical_committed.lock().unwrap_or_else(|e| e.into_inner()).remove(&xid); continue;
            };
            match self.logical_change_log.append(record) {
                Ok(_) => { appended = true; self.logical_committed.lock().unwrap_or_else(|e| e.into_inner()).remove(&xid); }
                Err(e) => { retry.push(entry); if first_err.is_none() { first_err = Some(e); } }
            }
        }
        if !retry.is_empty() {
            let mut pending = self.logical_pending.lock().unwrap_or_else(|e| e.into_inner());
            for entry in retry { pending.entry(entry.xid).or_insert(entry); }
        }
        if appended { self.prune_logical_change_log(); self.logical_wake.notify_all(); }
        first_err.map_or(Ok(()), Err)
    }

}
