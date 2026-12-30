//! Ordered per-commit logical row-change stream (`docs/design/next-generation.md` §6, R3/R4).
//!
//! Changes are recorded directly as statements execute when `wal_level = logical` (never by
//! diffing B+trees after commit). Each transaction accumulates events in a savepoint-aware
//! [`LogicalChangeRecorder`]; on durable commit, the sealed [`LogicalCommitRecord`] is appended
//! in commit order to [`LogicalChangeLog`].
//!
//! Synchronous, no async runtime, wasm32-compatible.

use pgarbor_common::{BranchId, CommitSeq, Oid, PgError, RelId, Result, SqlState};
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

#[path = "logical_changes_log.rs"]
mod log;
pub use log::{
    commit_record_key, decode_commit_record, encode_commit_record, load_commit_records,
    persist_commit_record, LogicalChangeLog, LogicalChangeRecorder,
};
