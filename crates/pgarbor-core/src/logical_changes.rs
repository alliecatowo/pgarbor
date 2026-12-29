//! Ordered per-commit logical row-change stream (`docs/design/next-generation.md` §6, R3/R4).
//!
//! Changes are recorded directly as statements execute when `wal_level = logical` (never by
//! diffing B+trees after commit). Each transaction accumulates events in a savepoint-aware
//! [`LogicalChangeRecorder`]; on durable commit, the sealed [`LogicalCommitRecord`] is appended
//! in commit order to [`LogicalChangeLog`].
//!
//! Synchronous, no async runtime, wasm32-compatible.

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

use pgarbor_common::{BranchId, CommitSeq, KvRead, KvWrite, Oid, PgError, RelId, Result, SqlState};
use serde::{Deserialize, Serialize};

/// Byte stride used by `Container::commit_position()` (`commit_seq * 4096`).
pub const COMMIT_POSITION_STRIDE: u64 = 4096;

/// Difference between the Unix epoch (1970-01-01) and PostgreSQL epoch (2000-01-01) in ms.
pub const PG_EPOCH_UNIX_MS: i64 = 946_684_800_000;

/// Encoding format version for persisted [`LogicalCommitRecord`] values.
pub const LOGICAL_RECORD_VERSION: u8 = 1;

/// Maximum serialized size accepted for a single logical commit record (64 MiB).
pub const MAX_LOGICAL_RECORD_BYTES: usize = 64 * 1024 * 1024;

/// Key prefix used when storing logical commit records in a KV tree.
pub const LOGICAL_LOG_KEY_PREFIX: &[u8] = b"lchg:";

/// PostgreSQL `wal_level` setting values.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum WalLevel {
    Minimal,
    #[default]
    Replica,
    Logical,
}

impl WalLevel {
    /// Parse a `wal_level` GUC string (case-insensitive, surrounding whitespace trimmed).
    pub fn parse(value: &str) -> Result<WalLevel> {
        match value.trim().to_ascii_lowercase().as_str() {
            "minimal" => Ok(WalLevel::Minimal),
            "replica" => Ok(WalLevel::Replica),
            "logical" => Ok(WalLevel::Logical),
            _ => Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("invalid value for parameter \"wal_level\": \"{value}\""),
            )
            .with_hint("Available values: minimal, replica, logical.")),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            WalLevel::Minimal => "minimal",
            WalLevel::Replica => "replica",
            WalLevel::Logical => "logical",
        }
    }

    /// True only when `wal_level = logical`.
    pub fn records_logical_changes(self) -> bool {
        self == WalLevel::Logical
    }
}

/// Convert a durable `CommitSeq` to the engine's LSN representation (`commit_seq * 4096`).
pub fn commit_lsn_for_seq(commit_seq: CommitSeq) -> u64 {
    commit_seq.0.saturating_mul(COMMIT_POSITION_STRIDE)
}

/// Convert Unix epoch milliseconds to PostgreSQL epoch microseconds (2000-01-01 00:00:00 UTC).
pub fn unix_ms_to_pg_us(unix_ms: u64) -> i64 {
    let signed_ms = i64::try_from(unix_ms).unwrap_or(i64::MAX);
    signed_ms.saturating_sub(PG_EPOCH_UNIX_MS).saturating_mul(1000)
}

/// Mirror of PostgreSQL `relreplident` (`d`, `n`, `f`, `i`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum LogicalReplicaIdentity {
    #[default]
    Default,
    Nothing,
    Full,
    Index,
}

impl LogicalReplicaIdentity {
    pub fn as_byte(self) -> u8 {
        match self {
            LogicalReplicaIdentity::Default => b'd',
            LogicalReplicaIdentity::Nothing => b'n',
            LogicalReplicaIdentity::Full => b'f',
            LogicalReplicaIdentity::Index => b'i',
        }
    }

    pub fn from_byte(b: u8) -> Result<LogicalReplicaIdentity> {
        match b {
            b'd' => Ok(LogicalReplicaIdentity::Default),
            b'n' => Ok(LogicalReplicaIdentity::Nothing),
            b'f' => Ok(LogicalReplicaIdentity::Full),
            b'i' => Ok(LogicalReplicaIdentity::Index),
            _ => Err(PgError::corruption(format!("invalid logical replica identity byte: 0x{b:02x}"))),
        }
    }
}

/// Column description emitted inside a Relation schema change event.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogicalColumn {
    pub attnum: i16,
    pub name: String,
    pub type_oid: Oid,
    pub type_mod: i32,
    /// True when the column belongs to the relation's replica identity key.
    pub is_key: bool,
    pub dropped: bool,
}

/// Relation schema metadata emitted before DML/TRUNCATE events for that relation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogicalRelation {
    pub rel_id: RelId,
    pub namespace: String,
    pub name: String,
    pub replica_identity: LogicalReplicaIdentity,
    pub columns: Vec<LogicalColumn>,
}

impl LogicalRelation {
    /// Deterministic FNV-1a 64-bit hash of the relation schema, used to detect schema changes.
    pub fn schema_hash(&self) -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        let mix = |h: &mut u64, bytes: &[u8]| {
            for &b in bytes {
                *h ^= u64::from(b);
                *h = h.wrapping_mul(0x0100_0000_01b3);
            }
        };
        mix(&mut h, &self.rel_id.to_be_bytes());
        mix(&mut h, &(self.namespace.len() as u32).to_be_bytes());
        mix(&mut h, self.namespace.as_bytes());
        mix(&mut h, &(self.name.len() as u32).to_be_bytes());
        mix(&mut h, self.name.as_bytes());
        mix(&mut h, &[self.replica_identity.as_byte()]);
        mix(&mut h, &(self.columns.len() as u32).to_be_bytes());
        for col in &self.columns {
            mix(&mut h, &col.attnum.to_be_bytes());
            mix(&mut h, &(col.name.len() as u32).to_be_bytes());
            mix(&mut h, col.name.as_bytes());
            mix(&mut h, &col.type_oid.to_be_bytes());
            mix(&mut h, &col.type_mod.to_be_bytes());
            mix(&mut h, &[u8::from(col.is_key), u8::from(col.dropped)]);
        }
        h
    }
}

/// Column value representation matching PostgreSQL `pgoutput` `TupleData` kinds.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum LogicalColumnValue {
    /// SQL NULL (`'n'`).
    Null,
    /// Unchanged TOAST value omitted from an UPDATE (`'u'`).
    UnchangedToast,
    /// Text-formatted value (`'t'`).
    Text(String),
    /// Binary-formatted value (`'b'`).
    Binary(Vec<u8>),
}

impl LogicalColumnValue {
    fn encoded_size(&self) -> usize {
        match self {
            LogicalColumnValue::Null | LogicalColumnValue::UnchangedToast => 1,
            LogicalColumnValue::Text(s) => 5usize.saturating_add(s.len()),
            LogicalColumnValue::Binary(b) => 5usize.saturating_add(b.len()),
        }
    }
}

/// Ordered column values for a single row image or replica-identity key.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogicalTuple {
    pub values: Vec<LogicalColumnValue>,
}

impl LogicalTuple {
    pub fn new(values: Vec<LogicalColumnValue>) -> Self {
        Self { values }
    }

    pub fn encoded_size(&self) -> usize {
        self.values.iter().fold(2usize, |acc, v| acc.saturating_add(v.encoded_size()))
    }
}

/// Replication origin metadata stamped on a commit for loop-free bidirectional replication.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogicalOriginMeta {
    pub origin_id: u32,
    pub origin_name: String,
    pub origin_lsn: u64,
    pub origin_timestamp_us: i64,
}

/// Origin filtering policy for logical decoding streams (PostgreSQL 18 `origin` parameter).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum OriginFilter {
    /// Forward all changes regardless of origin (`origin = 'any'`).
    #[default]
    Any,
    /// Forward only locally originated changes (`origin = 'none'`).
    None,
    /// Forward all changes except those stamped with this specific origin id.
    ExcludeOrigin(u32),
}

impl OriginFilter {
    /// Returns true if a commit carrying `origin` passes this filter.
    pub fn allows(self, origin: Option<&LogicalOriginMeta>) -> bool {
        match self {
            OriginFilter::Any => true,
            OriginFilter::None => origin.is_none(),
            OriginFilter::ExcludeOrigin(excluded) => origin.is_none_or(|o| o.origin_id != excluded),
        }
    }
}

/// One logical change recorded directly during DML, TRUNCATE, or DDL/message execution.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum LogicalChangeKind {
    Relation(LogicalRelation),
    Insert {
        rel_id: RelId,
        new_tuple: LogicalTuple,
    },
    Update {
        rel_id: RelId,
        old_key: Option<LogicalTuple>,
        old_tuple: Option<LogicalTuple>,
        new_tuple: LogicalTuple,
    },
    Delete {
        rel_id: RelId,
        old_key: Option<LogicalTuple>,
        old_tuple: Option<LogicalTuple>,
    },
    Truncate {
        rel_ids: Vec<RelId>,
        cascade: bool,
        restart_identity: bool,
    },
    Origin(LogicalOriginMeta),
    Message {
        transactional: bool,
        prefix: String,
        content: Vec<u8>,
    },
}

impl LogicalChangeKind {
    /// Approximate wire/WAL byte footprint for retention accounting.
    pub fn approx_bytes(&self) -> usize {
        match self {
            LogicalChangeKind::Relation(rel) => {
                let cols: usize = rel
                    .columns
                    .iter()
                    .map(|c| c.name.len().saturating_add(12))
                    .fold(0usize, usize::saturating_add);
                rel.namespace
                    .len()
                    .saturating_add(rel.name.len())
                    .saturating_add(cols)
                    .saturating_add(16)
            }
            LogicalChangeKind::Insert { new_tuple, .. } => 6usize.saturating_add(new_tuple.encoded_size()),
            LogicalChangeKind::Update { old_key, old_tuple, new_tuple, .. } => {
                let old_bytes = old_key
                    .as_ref()
                    .map_or(0, |t| 1usize.saturating_add(t.encoded_size()))
                    .saturating_add(old_tuple.as_ref().map_or(0, |t| 1usize.saturating_add(t.encoded_size())));
                6usize.saturating_add(old_bytes).saturating_add(new_tuple.encoded_size())
            }
            LogicalChangeKind::Delete { old_key, old_tuple, .. } => {
                let old_bytes = old_key
                    .as_ref()
                    .map_or(0, |t| 1usize.saturating_add(t.encoded_size()))
                    .saturating_add(old_tuple.as_ref().map_or(0, |t| 1usize.saturating_add(t.encoded_size())));
                5usize.saturating_add(old_bytes)
            }
            LogicalChangeKind::Truncate { rel_ids, .. } => {
                6usize.saturating_add(rel_ids.len().saturating_mul(4))
            }
            LogicalChangeKind::Origin(meta) => 10usize.saturating_add(meta.origin_name.len()),
            LogicalChangeKind::Message { prefix, content, .. } => {
                16usize.saturating_add(prefix.len()).saturating_add(content.len())
            }
        }
    }
}

/// Ordered event within a single committed transaction.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogicalChangeEvent {
    pub seq_in_txn: u64,
    pub kind: LogicalChangeKind,
}

/// Sealed per-commit logical change record appended to [`LogicalChangeLog`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogicalCommitRecord {
    pub branch: BranchId,
    pub database: Oid,
    pub commit_seq: CommitSeq,
    /// LSN of the commit record (`commit_seq * 4096`).
    pub lsn: u64,
    /// End LSN (start of the next position, `lsn + 4096` minimum).
    pub end_lsn: u64,
    pub xid: u64,
    /// Microseconds since PostgreSQL epoch (2000-01-01 00:00:00 UTC).
    pub commit_time_us: i64,
    /// Replication origin that produced this commit, or `None` for local commits.
    pub origin: Option<LogicalOriginMeta>,
    /// Ordered events recorded during execution of this transaction.
    pub changes: Vec<LogicalChangeEvent>,
    /// Serialized byte footprint used for `max_slot_wal_keep_size` retention tracking.
    pub encoded_bytes: usize,
}

impl LogicalCommitRecord {
    /// Compute the serialized footprint for BEGIN + events + COMMIT framing.
    pub fn compute_encoded_bytes(origin: Option<&LogicalOriginMeta>, changes: &[LogicalChangeEvent]) -> usize {
        // BEGIN (21 bytes) + COMMIT (26 bytes) + optional ORIGIN header.
        let mut total: usize = 21 + 26;
        if let Some(o) = origin {
            total = total.saturating_add(10usize.saturating_add(o.origin_name.len()));
        }
        for ev in changes {
            total = total.saturating_add(ev.kind.approx_bytes());
        }
        total
    }
}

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
            if record.commit_seq < last.commit_seq || record.lsn < last.lsn {
                return Err(PgError::internal(format!(
                    "logical change log out of order: got commit_seq {} (lsn {}) after {} (lsn {})",
                    record.commit_seq.0, record.lsn, last.commit_seq.0, last.lsn
                )));
            }
            if record.lsn == last.lsn {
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
