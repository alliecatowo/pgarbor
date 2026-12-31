//! Savepoint-aware logical change recorder, commit log, and versioned KV persistence.
use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

use pgarbor_common::{BranchId, CommitSeq, KvRead, KvWrite, Oid, PgError, RelId, Result, SqlState};

use super::{
    commit_lsn_for_seq, LogicalChangeEvent, LogicalChangeKind, LogicalCommitRecord,
    LogicalOriginMeta, LogicalRelation, LogicalTuple, OriginFilter, WalLevel,
    COMMIT_POSITION_STRIDE, LOGICAL_LOG_KEY_PREFIX, LOGICAL_RECORD_VERSION,
    MAX_LOGICAL_RECORD_BYTES,
};

/// Savepoint-aware per-transaction recorder.
///
/// All `record_*` methods are immediate no-ops when `wal_level != WalLevel::Logical`.
#[derive(Clone, Debug)]
pub struct LogicalChangeRecorder {
    wal_level: WalLevel,
    branch: BranchId,
    database: Oid,
    xid: u64,
    origin: Option<LogicalOriginMeta>,
    events: Vec<LogicalChangeEvent>,
    emitted_relations: BTreeMap<RelId, u64>,
    next_seq: u64,
}

impl LogicalChangeRecorder {
    pub fn new(wal_level: WalLevel, branch: BranchId, database: Oid, xid: u64) -> Self {
        Self {
            wal_level,
            branch,
            database,
            xid,
            origin: None,
            events: Vec::new(),
            emitted_relations: BTreeMap::new(),
            next_seq: 0,
        }
    }

    pub fn wal_level(&self) -> WalLevel {
        self.wal_level
    }

    pub fn is_recording(&self) -> bool {
        self.wal_level.records_logical_changes()
    }

    pub fn event_count(&self) -> usize {
        self.events.len()
    }

    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    pub fn set_xid(&mut self, xid: u64) {
        self.xid = xid;
    }

    /// Stamp the transaction with its replication origin (for loop-free apply tracking).
    pub fn set_origin(&mut self, origin: Option<LogicalOriginMeta>) {
        self.origin = origin;
    }

    pub fn origin(&self) -> Option<&LogicalOriginMeta> {
        self.origin.as_ref()
    }

    /// Capture an undo marker for a SQL `SAVEPOINT`.
    pub fn savepoint(&self) -> usize {
        self.events.len()
    }

    /// Discard events recorded after `mark` and rebuild the emitted relation schema cache.
    pub fn rollback_to(&mut self, mark: usize) {
        if mark < self.events.len() {
            self.events.truncate(mark);
            self.next_seq = self.events.last().map_or(0, |e| e.seq_in_txn.saturating_add(1));
            self.emitted_relations.clear();
            for ev in &self.events {
                if let LogicalChangeKind::Relation(rel) = &ev.kind {
                    self.emitted_relations.insert(rel.rel_id, rel.schema_hash());
                }
            }
        }
    }

    /// Record a relation schema message if this relation has not yet been emitted with this schema.
    pub fn record_relation(&mut self, relation: LogicalRelation) -> bool {
        if !self.is_recording() {
            return false;
        }
        let hash = relation.schema_hash();
        if self.emitted_relations.get(&relation.rel_id) == Some(&hash) {
            return false;
        }
        self.emitted_relations.insert(relation.rel_id, hash);
        self.push(LogicalChangeKind::Relation(relation));
        true
    }

    /// Record an INSERT row change, emitting `relation` first if not yet emitted or altered.
    pub fn record_insert(&mut self, relation: Option<LogicalRelation>, rel_id: RelId, new_tuple: LogicalTuple) {
        if !self.is_recording() {
            return;
        }
        if let Some(rel) = relation {
            self.record_relation(rel);
        }
        self.push(LogicalChangeKind::Insert { rel_id, new_tuple });
    }

    /// Record an UPDATE row change, emitting `relation` first if not yet emitted or altered.
    pub fn record_update(
        &mut self,
        relation: Option<LogicalRelation>,
        rel_id: RelId,
        old_key: Option<LogicalTuple>,
        old_tuple: Option<LogicalTuple>,
        new_tuple: LogicalTuple,
    ) {
        if !self.is_recording() {
            return;
        }
        if let Some(rel) = relation {
            self.record_relation(rel);
        }
        self.push(LogicalChangeKind::Update { rel_id, old_key, old_tuple, new_tuple });
    }

    /// Record a DELETE row change, emitting `relation` first if not yet emitted or altered.
    pub fn record_delete(
        &mut self,
        relation: Option<LogicalRelation>,
        rel_id: RelId,
        old_key: Option<LogicalTuple>,
        old_tuple: Option<LogicalTuple>,
    ) {
        if !self.is_recording() {
            return;
        }
        if let Some(rel) = relation {
            self.record_relation(rel);
        }
        self.push(LogicalChangeKind::Delete { rel_id, old_key, old_tuple });
    }

    /// Record a TRUNCATE statement, emitting any provided relation schemas first.
    pub fn record_truncate(
        &mut self,
        relations: Vec<LogicalRelation>,
        rel_ids: Vec<RelId>,
        cascade: bool,
        restart_identity: bool,
    ) {
        if !self.is_recording() {
            return;
        }
        for rel in relations {
            self.record_relation(rel);
        }
        self.push(LogicalChangeKind::Truncate { rel_ids, cascade, restart_identity });
    }

    /// Record a logical decoding message (`pg_logical_emit_message`).
    pub fn record_message(&mut self, transactional: bool, prefix: String, content: Vec<u8>) {
        if !self.is_recording() {
            return;
        }
        self.push(LogicalChangeKind::Message { transactional, prefix, content });
    }

    /// Seal accumulated events into a durable [`LogicalCommitRecord`].
    ///
    /// Returns `None` when `wal_level != logical` or no events were recorded.
    pub fn finish_commit(self, commit_seq: CommitSeq, commit_time_us: i64) -> Option<LogicalCommitRecord> {
        if !self.is_recording() || self.events.is_empty() {
            return None;
        }
        let lsn = commit_lsn_for_seq(commit_seq);
        let end_lsn = lsn.saturating_add(COMMIT_POSITION_STRIDE);
        let encoded_bytes = LogicalCommitRecord::compute_encoded_bytes(self.origin.as_ref(), &self.events);
        Some(LogicalCommitRecord {
            branch: self.branch,
            database: self.database,
            commit_seq,
            lsn,
            end_lsn,
            xid: self.xid,
            commit_time_us,
            origin: self.origin,
            changes: self.events,
            encoded_bytes,
        })
    }

    /// View the currently buffered events without consuming the recorder.
    pub fn events(&self) -> &[LogicalChangeEvent] {
        &self.events
    }

    /// Estimated encoded byte footprint of this transaction's buffered logical changes.
    pub fn estimated_bytes(&self) -> usize {
        LogicalCommitRecord::compute_encoded_bytes(self.origin.as_ref(), &self.events)
    }

    fn push(&mut self, kind: LogicalChangeKind) {
        let seq_in_txn = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        self.events.push(LogicalChangeEvent { seq_in_txn, kind });
    }
}

#[derive(Debug, Default)]
struct ScopeLog {
    commits: Vec<LogicalCommitRecord>,
    /// Cumulative encoded bytes ever appended to this scope (for accurate retention deltas).
    total_bytes: u64,
    /// Bytes evicted by `truncate_before`.
    evicted_bytes: u64,
}

impl ScopeLog {
    fn retained_bytes_since(&self, restart_lsn: u64) -> u64 {
        let mut retained = 0u64;
        for rec in &self.commits {
            if rec.end_lsn > restart_lsn {
                retained = retained.saturating_add(rec.encoded_bytes as u64);
            }
        }
        retained
    }
}

#[derive(Debug, Default)]
struct LogState {
    scopes: BTreeMap<(BranchId, Oid), ScopeLog>,
}

/// Thread-safe ordered store of committed logical change records per `(branch, database)`.
#[derive(Debug, Default)]
pub struct LogicalChangeLog {
    state: Mutex<LogState>,
}

impl LogicalChangeLog {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, LogState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Append a committed record strictly in order. Returns the record's `end_lsn`.
    pub fn append(&self, mut record: LogicalCommitRecord) -> Result<u64> {
        if record.encoded_bytes == 0 {
            record.encoded_bytes =
                LogicalCommitRecord::compute_encoded_bytes(record.origin.as_ref(), &record.changes);
        }
        let mut state = self.lock();
        let scope = state.scopes.entry((record.branch, record.database)).or_default();
        if let Some(last) = scope.commits.last() {
            if record.commit_seq < last.commit_seq {
                return Err(PgError::internal(format!(
                    "logical change log out of order: got commit_seq {} (lsn {}) after {} (lsn {})",
                    record.commit_seq.0, record.lsn, last.commit_seq.0, last.lsn
                )));
            }
            if record.lsn <= last.lsn {
                record.lsn = last.end_lsn;
            }
            if record.end_lsn <= record.lsn {
                record.end_lsn = record.lsn.saturating_add(COMMIT_POSITION_STRIDE);
            }
        } else if record.end_lsn <= record.lsn {
            record.end_lsn = record.lsn.saturating_add(COMMIT_POSITION_STRIDE);
        }
        let end_lsn = record.end_lsn;
        scope.total_bytes = scope.total_bytes.saturating_add(record.encoded_bytes as u64);
        scope.commits.push(record);
        Ok(end_lsn)
    }

    /// Return ordered committed records with `end_lsn > start_lsn` passing `origin_filter`.
    pub fn commits_since(
        &self,
        branch: BranchId,
        database: Oid,
        start_lsn: u64,
        origin_filter: OriginFilter,
    ) -> Vec<LogicalCommitRecord> {
        let state = self.lock();
        let Some(scope) = state.scopes.get(&(branch, database)) else {
            return Vec::new();
        };
        scope
            .commits
            .iter()
            .filter(|rec| rec.end_lsn > start_lsn && origin_filter.allows(rec.origin.as_ref()))
            .cloned()
            .collect()
    }

    /// Return the total encoded bytes retained at or after `restart_lsn`.
    pub fn retained_bytes_since(&self, branch: BranchId, database: Oid, restart_lsn: u64) -> u64 {
        let state = self.lock();
        state
            .scopes
            .get(&(branch, database))
            .map_or(0, |scope| scope.retained_bytes_since(restart_lsn))
    }

    /// Return the latest `end_lsn` recorded for `(branch, database)`, or `0` if empty.
    pub fn latest_lsn(&self, branch: BranchId, database: Oid) -> u64 {
        let state = self.lock();
        state
            .scopes
            .get(&(branch, database))
            .and_then(|s| s.commits.last())
            .map_or(0, |r| r.end_lsn)
    }

    /// Return the earliest retained `lsn` for `(branch, database)`, or `None` if empty.
    pub fn earliest_lsn(&self, branch: BranchId, database: Oid) -> Option<u64> {
        let state = self.lock();
        state.scopes.get(&(branch, database)).and_then(|s| s.commits.first()).map(|r| r.lsn)
    }

    /// Return the count of retained commit records for `(branch, database)`.
    pub fn commit_count(&self, branch: BranchId, database: Oid) -> usize {
        let state = self.lock();
        state.scopes.get(&(branch, database)).map_or(0, |s| s.commits.len())
    }

    /// Return all `(branch, database)` scopes currently retaining commit records.
    pub fn scopes(&self) -> Vec<(BranchId, Oid)> {
        self.lock().scopes.keys().copied().collect()
    }

    /// Drop retained commits strictly before `min_restart_lsn` (`end_lsn <= min_restart_lsn`).
    /// Returns the number of evicted commit records.
    pub fn truncate_before(&self, branch: BranchId, database: Oid, min_restart_lsn: u64) -> usize {
        let mut state = self.lock();
        let Some(scope) = state.scopes.get_mut(&(branch, database)) else {
            return 0;
        };
        let keep_idx = scope.commits.partition_point(|rec| rec.end_lsn <= min_restart_lsn);
        if keep_idx == 0 {
            return 0;
        }
        for rec in scope.commits.drain(..keep_idx) {
            scope.evicted_bytes = scope.evicted_bytes.saturating_add(rec.encoded_bytes as u64);
        }
        keep_idx
    }

    /// Drop retained commits strictly before `min_restart_lsn` while keeping enough trailing
    /// commit records so total retained encoded bytes remain at least `keep_bytes` (`wal_keep_size`).
    ///
    /// When `keep_bytes == 0`, behaves identically to [`Self::truncate_before`].
    pub fn truncate_before_with_keep_bytes(
        &self,
        branch: BranchId,
        database: Oid,
        min_restart_lsn: u64,
        keep_bytes: u64,
    ) -> usize {
        if keep_bytes == 0 {
            return self.truncate_before(branch, database, min_restart_lsn);
        }
        let mut state = self.lock();
        let Some(scope) = state.scopes.get_mut(&(branch, database)) else {
            return 0;
        };
        let eligible_end = scope.commits.partition_point(|rec| rec.end_lsn <= min_restart_lsn);
        if eligible_end == 0 {
            return 0;
        }
        let mut retained = 0u64;
        let mut min_keep_idx = scope.commits.len();
        for (idx, rec) in scope.commits.iter().enumerate().rev() {
            retained = retained.saturating_add(rec.encoded_bytes as u64);
            min_keep_idx = idx;
            if retained >= keep_bytes {
                break;
            }
        }
        let evict_end = eligible_end.min(min_keep_idx);
        if evict_end == 0 {
            return 0;
        }
        for rec in scope.commits.drain(..evict_end) {
            scope.evicted_bytes = scope.evicted_bytes.saturating_add(rec.encoded_bytes as u64);
        }
        evict_end
    }

    /// True if `record` exceeds `work_mem_bytes` (`logical_decoding_work_mem` spill threshold).
    pub fn exceeds_work_mem(record: &LogicalCommitRecord, work_mem_bytes: usize) -> bool {
        let bytes = if record.encoded_bytes > 0 {
            record.encoded_bytes
        } else {
            LogicalCommitRecord::compute_encoded_bytes(record.origin.as_ref(), &record.changes)
        };
        bytes > work_mem_bytes
    }

    /// True if `recorder`'s buffered changes exceed `work_mem_bytes` and should spill.
    pub fn should_spill_reorder_buffer(recorder: &LogicalChangeRecorder, work_mem_bytes: usize) -> bool {
        recorder.estimated_bytes() > work_mem_bytes
    }

    /// Clear all retained records for `branch` (called on branch reset or deletion).
    pub fn invalidate_branch(&self, branch: BranchId) -> usize {
        let mut state = self.lock();
        let keys: Vec<(BranchId, Oid)> = state.scopes.keys().copied().filter(|(b, _)| *b == branch).collect();
        let mut removed = 0usize;
        for key in keys {
            if let Some(scope) = state.scopes.remove(&key) {
                removed = removed.saturating_add(scope.commits.len());
            }
        }
        removed
    }
}

/// FNV-1a 32-bit integrity checksum over encoded logical records.
fn checksum32(bytes: &[u8]) -> u32 {
    let mut h: u32 = 0x811c_9dc5;
    for &b in bytes {
        h ^= u32::from(b);
        h = h.wrapping_mul(0x0100_0193);
    }
    h
}

/// Encode a [`LogicalCommitRecord`] into a versioned, checksummed byte slice.
///
/// Format: `[version: u8 = 1][payload_len: u32 BE][checksum: u32 BE][json payload]`.
pub fn encode_commit_record(record: &LogicalCommitRecord) -> Result<Vec<u8>> {
    let payload = serde_json::to_vec(record)
        .map_err(|e| PgError::internal(format!("failed to encode logical commit record: {e}")))?;
    if payload.len() > MAX_LOGICAL_RECORD_BYTES {
        return Err(PgError::new(
            SqlState::PROGRAM_LIMIT_EXCEEDED,
            format!("logical commit record exceeds maximum size ({} bytes)", payload.len()),
        ));
    }
    let len = payload.len() as u32;
    let cksum = checksum32(&payload);
    let mut out = Vec::with_capacity(9usize.saturating_add(payload.len()));
    out.push(LOGICAL_RECORD_VERSION);
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(&cksum.to_be_bytes());
    out.extend_from_slice(&payload);
    Ok(out)
}

/// Decode a versioned, checksummed [`LogicalCommitRecord`], rejecting corruption with `XX001`.
pub fn decode_commit_record(bytes: &[u8]) -> Result<LogicalCommitRecord> {
    if bytes.len() < 9 {
        return Err(PgError::corruption("truncated logical commit record header"));
    }
    let version = bytes[0];
    if version != LOGICAL_RECORD_VERSION {
        return Err(PgError::corruption(format!("unsupported logical commit record version: {version}")));
    }
    let len = u32::from_be_bytes([bytes[1], bytes[2], bytes[3], bytes[4]]) as usize;
    if len > MAX_LOGICAL_RECORD_BYTES {
        return Err(PgError::corruption(format!("logical commit record length {len} exceeds limit")));
    }
    let expected = u32::from_be_bytes([bytes[5], bytes[6], bytes[7], bytes[8]]);
    let rest = &bytes[9..];
    if rest.len() != len {
        return Err(PgError::corruption(format!(
            "logical commit record length mismatch: header says {len}, got {}",
            rest.len()
        )));
    }
    let actual = checksum32(rest);
    if actual != expected {
        return Err(PgError::corruption(format!(
            "logical commit record checksum mismatch: expected 0x{expected:08x}, got 0x{actual:08x}"
        )));
    }
    serde_json::from_slice(rest)
        .map_err(|e| PgError::corruption(format!("invalid logical commit record payload: {e}")))
}

/// Build the KV key for persisting a commit record in a directory or metadata store.
pub fn commit_record_key(branch: BranchId, database: Oid, lsn: u64) -> Vec<u8> {
    let mut key = Vec::with_capacity(LOGICAL_LOG_KEY_PREFIX.len() + 16 + 4 + 8);
    key.extend_from_slice(LOGICAL_LOG_KEY_PREFIX);
    key.extend_from_slice(branch.as_bytes());
    key.extend_from_slice(&database.to_be_bytes());
    key.extend_from_slice(&lsn.to_be_bytes());
    key
}

/// Persist one [`LogicalCommitRecord`] into any `KvWrite` store.
pub fn persist_commit_record(kv: &mut dyn KvWrite, record: &LogicalCommitRecord) -> Result<()> {
    let key = commit_record_key(record.branch, record.database, record.lsn);
    let val = encode_commit_record(record)?;
    kv.put(&key, &val)
}

/// Load all persisted [`LogicalCommitRecord`] entries for `(branch, database)` in LSN order.
pub fn load_commit_records(kv: &dyn KvRead, branch: BranchId, database: Oid) -> Result<Vec<LogicalCommitRecord>> {
    let mut prefix = Vec::with_capacity(LOGICAL_LOG_KEY_PREFIX.len() + 16 + 4);
    prefix.extend_from_slice(LOGICAL_LOG_KEY_PREFIX);
    prefix.extend_from_slice(branch.as_bytes());
    prefix.extend_from_slice(&database.to_be_bytes());
    let mut out = Vec::new();
    for item in kv.scan_prefix(&prefix)? {
        let (_, val) = item?;
        out.push(decode_commit_record(&val)?);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logical_changes::LogicalColumnValue;

    fn sample_commit(seq: u64, encoded_bytes: usize) -> LogicalCommitRecord {
        let lsn = seq * COMMIT_POSITION_STRIDE;
        LogicalCommitRecord {
            branch: BranchId([0; 16]),
            database: 5,
            commit_seq: CommitSeq(seq),
            lsn,
            end_lsn: lsn + COMMIT_POSITION_STRIDE,
            xid: seq,
            commit_time_us: seq as i64,
            origin: None,
            changes: Vec::new(),
            encoded_bytes,
        }
    }

    #[test]
    fn truncate_before_with_keep_bytes_enforces_retention_floor() {
        let log = LogicalChangeLog::new();
        let b = BranchId([0; 16]);
        for seq in 1..=3 {
            log.append(sample_commit(seq, 100)).unwrap();
        }
        // Keep floor 150 retains commits 2 and 3 (200 bytes >= 150) and evicts commit 1.
        let evicted = log.truncate_before_with_keep_bytes(b, 5, 10 * COMMIT_POSITION_STRIDE, 150);
        assert_eq!(evicted, 1);
        assert_eq!(log.commit_count(b, 5), 2);
        assert_eq!(log.earliest_lsn(b, 5), Some(2 * COMMIT_POSITION_STRIDE));

        // Keep floor 500 > total retained (200) evicts nothing.
        assert_eq!(log.truncate_before_with_keep_bytes(b, 5, 10 * COMMIT_POSITION_STRIDE, 500), 0);
        assert_eq!(log.commit_count(b, 5), 2);

        // Keep floor 0 matches truncate_before and evicts remaining commits.
        assert_eq!(log.truncate_before_with_keep_bytes(b, 5, 10 * COMMIT_POSITION_STRIDE, 0), 2);
        assert_eq!(log.commit_count(b, 5), 0);
    }

    #[test]
    fn logical_decoding_work_mem_thresholds() {
        let mut rec = LogicalChangeRecorder::new(WalLevel::Logical, BranchId([0; 16]), 5, 42);
        assert_eq!(rec.estimated_bytes(), 47);
        rec.record_insert(None, 16384, LogicalTuple::new(vec![LogicalColumnValue::Text("a".repeat(200))]));
        let est = rec.estimated_bytes();
        assert!(est > 200);
        assert!(LogicalChangeLog::should_spill_reorder_buffer(&rec, est - 1));
        assert!(!LogicalChangeLog::should_spill_reorder_buffer(&rec, est));

        let sealed = rec.finish_commit(CommitSeq(1), 100).unwrap();
        assert!(LogicalChangeLog::exceeds_work_mem(&sealed, sealed.encoded_bytes - 1));
        assert!(!LogicalChangeLog::exceeds_work_mem(&sealed, sealed.encoded_bytes));
    }
}
