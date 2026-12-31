//! Bulk write, raw range scan/count, and batched sequence reservation fast paths for [`TxnKv`].
use super::{no_snapshot, RawRangeVisitor, TxnKv};
use crate::error;
use pgarbor_common::{KvRead, Result};
use std::ops::Bound;

impl<'t> TxnKv<'t> {
    /// Whether bulk overlay operations (`delete_range`) are currently safe
    /// (implicit single-statement transaction so `Exclusive` lock never persists across statements,
    /// no undo logging / savepoints, no open read views, no speculative token, not SERIALIZABLE).
    pub fn can_bulk_write(&mut self) -> bool {
        self.txn.kind == crate::types::TxnKind::Implicit
            && !self.txn.overlay.is_logging()
            && !self.txn.overlay.has_open_views()
            && self.txn.savepoints.is_empty()
            && self.txn.speculative.is_empty()
            && self.txn.isolation != crate::types::IsolationLevel::Serializable
    }

    /// Whether bulk sorted-run inserts (`put_sorted_*`) are currently safe. Unlike `delete_range`,
    /// `Overlay::put_sorted_run` records an O(1) undo sentinel when attempt undo logging is active,
    /// so `is_logging()` is permitted as long as no explicit savepoint, open read view, speculative
    /// token, or SERIALIZABLE isolation is active.
    pub fn can_bulk_insert(&mut self) -> bool {
        self.txn.kind == crate::types::TxnKind::Implicit
            && !self.txn.overlay.has_open_views()
            && self.txn.savepoints.is_empty()
            && self.txn.speculative.is_empty()
            && self.txn.isolation != crate::types::IsolationLevel::Serializable
    }

    /// Whether any other session currently holds or waits for a key lock under any of `prefixes`.
    pub fn has_other_key_locks_with_prefixes(&self, prefixes: &[&[u8]]) -> bool {
        self.txn.engine.locks().has_other_key_locks_with_prefixes(
            self.txn.session.id,
            self.txn.branch,
            self.txn.database,
            prefixes,
        )
    }

    /// Record a half-open `[start, end)` range deletion on the overlay. Caller must have verified
    /// [`TxnKv::can_bulk_write`] and absence of conflicting concurrent row locks.
    pub fn delete_range(&mut self, start: &[u8], end: &[u8]) -> Result<()> {
        self.txn.check_not_failed()?;
        if self.txn.read_only && !self.txn.temp_writes {
            return Err(error::read_only_transaction(self.command));
        }
        self.txn.snapshot.as_ref().ok_or_else(no_snapshot)?;
        if !self.can_bulk_write() {
            return Err(error::internal("delete_range requires no savepoints, open views, or SERIALIZABLE"));
        }
        self.txn.overlay.delete_range(start, end)?;
        self.txn.wrote = true;
        self.txn.request_xid();
        Ok(())
    }

    /// Store a pre-validated strictly ascending run of fresh `(key, value)` pairs on the overlay.
    pub fn put_sorted_fresh(&mut self, entries: Vec<(Vec<u8>, Vec<u8>)>) -> Result<()> {
        self.txn.check_not_failed()?;
        if self.txn.read_only && !self.txn.temp_writes {
            return Err(error::read_only_transaction(self.command));
        }
        if entries.is_empty() {
            return Ok(());
        }
        self.txn.overlay.put_sorted_fresh(entries)?;
        self.txn.wrote = true;
        self.txn.request_xid();
        Ok(())
    }

    /// Store a packed fixed-width strictly ascending run of fresh entries on the overlay.
    pub fn put_sorted_fixed(&mut self, key_len: usize, val_len: usize, bytes: Vec<u8>) -> Result<()> {
        self.txn.check_not_failed()?;
        if self.txn.read_only && !self.txn.temp_writes {
            return Err(error::read_only_transaction(self.command));
        }
        if bytes.is_empty() {
            return Ok(());
        }
        self.txn.overlay.put_sorted_fixed(key_len, val_len, bytes)?;
        self.txn.wrote = true;
        self.txn.request_xid();
        Ok(())
    }

    /// Store a packed variable-width strictly ascending run of fresh entries on the overlay.
    pub fn put_sorted_packed(
        &mut self,
        key_offsets: Vec<u32>,
        val_offsets: Vec<u32>,
        keys: Vec<u8>,
        vals: Vec<u8>,
    ) -> Result<()> {
        self.txn.check_not_failed()?;
        if self.txn.read_only && !self.txn.temp_writes {
            return Err(error::read_only_transaction(self.command));
        }
        if key_offsets.len() <= 1 {
            return Ok(());
        }
        self.txn.overlay.put_sorted_packed(key_offsets, val_offsets, keys, vals)?;
        self.txn.wrote = true;
        self.txn.request_xid();
        Ok(())
    }

    /// Visit every inline `(key, value)` slice in half-open `[start, end)` directly from the
    /// snapshot tree when neither the overlay nor SSI complicates the range. Returns `Ok(true)` if
    /// all entries were visited; `Ok(false)` means the caller should fall back to `scan`.
    pub fn visit_prefix_raw(
        &self,
        start: &[u8],
        end: &[u8],
        f: RawRangeVisitor<'_>,
    ) -> Result<bool> {
        let snap = self.txn.snapshot.as_ref().ok_or_else(no_snapshot)?;
        if start >= end {
            return Ok(true);
        }
        if self.txn.isolation == crate::types::IsolationLevel::Serializable
            || snap.later.is_some()
            || self.txn.overlay.overlaps_range(start, end)
        {
            return Ok(false);
        }
        let mut ticks = 0u32;
        pgarbor_storage::btree::bulk::for_each_range(
            snap.tree.snapshot(),
            snap.tree.root(),
            start,
            end,
            &mut |k, v| {
                ticks = ticks.wrapping_add(1);
                if ticks.trailing_zeros() >= 10 {
                    self.txn.check_interrupts()?;
                }
                f(k, v)
            },
        )
    }

    /// Count live keys in half-open `[start, end)` without decoding tuples or allocating per-row
    /// `Vec<u8>` buffers when the overlay does not complicate the range.
    pub fn count_prefix_range(&self, start: &[u8], end: &[u8]) -> Result<u64> {
        let snap = self.txn.snapshot.as_ref().ok_or_else(no_snapshot)?;
        if start >= end {
            return Ok(0);
        }
        let over = &self.txn.overlay;
        let has_rd = over.range_deletes.iter().any(|(s, e)| s.as_slice() < end && e.as_slice() > start);
        let has_runs = over.sorted_runs.iter().any(|r| {
            r.first_key().is_some_and(|f| f < end) && r.last_key().is_some_and(|l| l >= start)
        });
        let full_rd = over.range_deletes.iter().any(|(s, e)| s.as_slice() <= start && e.as_slice() >= end);
        if full_rd || (snap.later.is_none() && !has_rd && !has_runs) {
            let mut count = if full_rd {
                0u64
            } else {
                pgarbor_storage::btree::bulk::count_range(snap.tree.snapshot(), snap.tree.root(), start, end)?
            };
            if full_rd && has_runs {
                return self.scan(Bound::Included(start), Bound::Excluded(end)).map(|mut it| {
                    it.try_fold(0u64, |acc, r| r.map(|_| acc + 1))
                })?;
            }
            for (k, v) in over.map.range::<[u8], _>((Bound::Included(start), Bound::Excluded(end))) {
                let in_base = if full_rd { false } else { snap.base_get(k)?.is_some() };
                match (in_base, v.is_some()) {
                    (false, true) => count = count.saturating_add(1),
                    (true, false) => count = count.saturating_sub(1),
                    _ => {}
                }
            }
            return Ok(count);
        }
        let mut count = 0u64;
        for item in self.scan(Bound::Included(start), Bound::Excluded(end))? {
            let _ = item?;
            count += 1;
        }
        Ok(count)
    }

    /// Reserve a batch of `count` ascending values from a non-cycling, positive-increment
    /// `CACHE 1` sequence in one mutex lock acquisition. Returns `Ok(None)` when the caller
    /// should fall back to per-row `seq_nextval` (e.g., limit reached, cycling, descending,
    /// detached sequences, or pre-populated session cache).
    pub fn reserve_sequence_batch(
        &mut self,
        relid: pgarbor_common::RelId,
        params: &crate::sequence::SequenceParams,
        count: usize,
    ) -> Result<Option<Vec<i64>>> {
        use crate::sequence::state::{seq_key, SequenceState, SEQ_LOG_VALS};
        use crate::sequence::store::{SeqCacheKey, SeqEntry};
        self.txn.check_not_failed()?;
        if !self.txn.temp_writes {
            self.txn.check_writable("nextval()")?;
        }
        if count == 0 {
            return Ok(Some(Vec::new()));
        }
        if self.txn.detached_sequences.is_some()
            || params.cycle
            || params.increment <= 0
            || params.cache > 1
        {
            return Ok(None);
        }
        let skey = (self.txn.database, relid);
        {
            let guard = self.txn.session.sequences.lock().unwrap_or_else(|e| e.into_inner());
            if guard.cached.get(&skey).is_some_and(|q| !q.is_empty()) {
                return Ok(None);
            }
        }
        let compute = |cur: &SequenceState| -> Option<(Vec<i64>, i64)> {
            let mut vals = Vec::with_capacity(count);
            let mut next = if !cur.is_called {
                cur.last_value
            } else {
                cur.last_value.checked_add(params.increment)?
            };
            if next > params.max_value || next < params.min_value {
                return None;
            }
            vals.push(next);
            for _ in 1..count {
                next = next.checked_add(params.increment)?;
                if next > params.max_value {
                    return None;
                }
                vals.push(next);
            }
            Some((vals, next))
        };
        let sk = seq_key(relid);
        // Sequence created/restarted inside this transaction lives in the overlay.
        if let Some(entry) = self.txn.overlay.get(&sk) {
            let Some(bytes) = entry else {
                return Err(error::internal(format!("sequence state for relation {relid} is missing")));
            };
            let cur = SequenceState::decode(relid, bytes)?;
            let Some((vals, last_val)) = compute(&cur) else {
                return Ok(None);
            };
            let new_state = SequenceState { last_value: last_val, log_cnt: 0, is_called: true };
            self.txn.overlay.put_unlogged(&sk, &new_state.encode()?)?;
            let mut guard = self.txn.session.sequences.lock().unwrap_or_else(|e| e.into_inner());
            guard.last.insert(skey, last_val);
            guard.lastval = Some(skey);
            return Ok(Some(vals));
        }
        let engine = std::sync::Arc::clone(&self.txn.engine);
        let ckey = SeqCacheKey { branch: self.txn.branch, database: self.txn.database, relid };
        let (vals, last_val, has_pending) = {
            let mut entries = engine.sequences().lock_entries();
            let (cur, prev_pending, force_log) = match entries.get(&ckey) {
                Some(e) => (e.state, e.pending_persist, false),
                None => {
                    let head = engine.branch_head(&ckey.branch, ckey.database)?;
                    match head.tree.get(&sk)? {
                        Some(bytes) => (SequenceState::decode(relid, &bytes)?, None, true),
                        None => return Err(error::internal(format!("sequence state for relation {relid} is missing"))),
                    }
                }
            };
            let Some((vals, last_val)) = compute(&cur) else {
                return Ok(None);
            };
            let mut rem = count as i64;
            let mut log = cur.log_cnt;
            let mut logged = false;
            if !cur.is_called || force_log {
                rem -= 1;
                log = SEQ_LOG_VALS;
                logged = true;
            }
            if rem > log {
                rem -= log;
                let period = SEQ_LOG_VALS + 1;
                let pos = (rem - 1) % period;
                log = SEQ_LOG_VALS - pos;
                logged = true;
            } else {
                log -= rem;
            }
            let (new_log_cnt, pending_persist) = if logged {
                let snap = engine.container().snapshot();
                let rec = pgarbor_branches::directory::load_record(&snap.directory(), &ckey.branch)?
                    .ok_or_else(|| pgarbor_branches::error::branch_id_not_found(&ckey.branch))?;
                if rec.state != pgarbor_branches::BranchState::Active {
                    return Err(pgarbor_branches::error::branch_deleted(&rec.name, &rec.id));
                }
                if rec.generation != self.txn.generation {
                    return Err(error::branch_changed_under_transaction(&rec.name));
                }
                if rec.database_root(ckey.database).is_none() {
                    return Err(error::database_not_in_branch(ckey.database, &rec.name));
                }
                let mut persist_last = last_val;
                let mut steps = 0i64;
                while steps < log {
                    match persist_last.checked_add(params.increment) {
                        Some(n) if n <= params.max_value => {
                            persist_last = n;
                            steps += 1;
                        }
                        _ => break,
                    }
                }
                (steps, Some(SequenceState { last_value: persist_last, log_cnt: 0, is_called: true }))
            } else {
                (log, prev_pending)
            };
            let has_pending = pending_persist.is_some();
            entries.insert(
                ckey,
                SeqEntry {
                    state: SequenceState { last_value: last_val, log_cnt: new_log_cnt, is_called: true },
                    pending_persist,
                },
            );
            if has_pending {
                engine.sequences().mark_pending();
            }
            (vals, last_val, has_pending)
        };
        let mut guard = self.txn.session.sequences.lock().unwrap_or_else(|e| e.into_inner());
        if has_pending {
            guard.pending_txn = Some(self.txn.id);
        }
        guard.last.insert(skey, last_val);
        guard.lastval = Some(skey);
        Ok(Some(vals))
    }
}
