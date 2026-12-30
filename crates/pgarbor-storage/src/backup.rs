//! Full and incremental page-tail backup, `.pgarc` archive segments, and PITR restore
//! (`docs/design/next-generation.md` §6, units C4 & R1).
//!
//! # Stream format
//! Both backups (`.pgbak`) and archive segments (`.pgarc`) use the same checksummed,
//! append-friendly binary framing (little-endian):
//!
//! - **Backup header** (64 bytes): `PGABAK\0\0`, version 1, kind (1 full, 2 incremental),
//!   `base_page_count`, `target_page_count`, `base_commit_seq`, `page_generation`, `page_size`,
//!   `flags` (0), `reserved` (0), `header_crc32c`.
//! - **Archive header** (64 bytes): `PGARC\0\0\0`, version 1, `flags` (0), `from_commit_seq`,
//!   `to_commit_seq`, `from_page_count`, `to_page_count`, `page_generation`, `page_size`,
//!   `header_crc32c`.
//! - **Metadata block**: `len u32 | json[len] | crc32c(json) u32`.
//! - **Superblock slot**: `slot[4096] | crc32c(slot) u32`.
//! - **Page records**: repeated `tag u8` (`1` = `page_id u64 | raw_page[ps] | crc32c(id||page) u32`;
//!   `0` = `record_count u64 | crc32c(running_crc || count_le) u32`, followed immediately by EOF).
//!
//! A full backup writes every non-free page in `1..=page_count` (skipping all-zero punched/unwritten
//! holes and `PageKind::FreeList` pages). An incremental backup writes every non-free page in
//! `(base_page_count + 1)..=page_count`. Because page ids are never reused and historical pages
//! reachable through resets/history remain in the earlier backup, nothing is missed after a reset.
//!
//! # Source identity and divergence detection
//! Each writable open records a random [`WriterId`] in directory key `Mbackup_identity`, and
//! compaction bumps `page_generation`. An incremental backup or archive segment is accepted only
//! when the source matches `db_uuid`, matches `page_generation`, has `commit_seq >= base.commit_seq`,
//! and lists a [`WriterEntry`] covering `(base.writer_id, base.commit_seq)`. This catches restored
//! copies, forked copies, and compacted files.

use crate::container::handle::Container;
use crate::container::options::{SyncMode, VerifyLevel};
use crate::container::snapshot::Snapshot;
use crate::error;
use crate::format::consts::SUPERBLOCK_SLOT_SIZE;
use crate::format::superblock::{now_unix_ms, random_db_uuid};
use pgarbor_common::{CommitSeq, DatabaseUuid, KvRead, PgError, Result};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Magic bytes for a backup stream header (`.pgbak`).
pub const BACKUP_MAGIC: [u8; 8] = *b"PGABAK\0\0";
/// Magic bytes for an archive segment header (`.pgarc`).
pub const ARCHIVE_MAGIC: [u8; 8] = *b"PGARC\0\0\0";
/// Supported format version for both `.pgbak` and `.pgarc`.
pub const BACKUP_FORMAT_VERSION: u32 = 1;
/// Fixed header length in bytes.
pub const STREAM_HEADER_LEN: usize = 64;
/// Conventional filename extension for PGArbor backups.
pub const BACKUP_EXTENSION: &str = "pgbak";
/// Conventional filename extension for PGArbor archive segments.
pub const ARCHIVE_EXTENSION: &str = "pgarc";
/// Temporary suffix used when writing backup/archive/restore files before atomic rename.
pub const BACKUP_TEMP_SUFFIX: &str = ".backup-tmp";
/// Directory tree metadata key storing JSON [`SourceIdentity`].
pub const META_BACKUP_IDENTITY: &[u8] = b"Mbackup_identity";
/// Maximum number of lineage entries retained inside `Mbackup_identity`.
const MAX_LINEAGE_ENTRIES: usize = 1024;
/// Fixed width of a commit LSN step (matches `Container::commit_position`).
const LSN_STEP: u64 = SUPERBLOCK_SLOT_SIZE as u64;

// ---------------------------------------------------------------------------------------------
// Identity & lineage
// ---------------------------------------------------------------------------------------------

/// Random 128-bit identifier for one writable open of a container.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct WriterId(pub [u8; 16]);

impl WriterId {
    pub const ZERO: WriterId = WriterId([0; 16]);

    pub fn random() -> WriterId {
        WriterId(random_db_uuid().0)
    }

    pub fn is_zero(&self) -> bool {
        self.0 == [0; 16]
    }

    pub fn to_hex(&self) -> String {
        let mut s = String::with_capacity(32);
        for b in self.0 {
            const HEX: &[u8; 16] = b"0123456789abcdef";
            s.push(HEX[(b >> 4) as usize] as char);
            s.push(HEX[(b & 0x0f) as usize] as char);
        }
        s
    }
}

/// One writer's contiguous commit span on a container.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WriterEntry {
    pub writer_id: WriterId,
    pub start_commit_seq: u64,
    pub end_commit_seq: u64,
}

impl WriterEntry {
    /// Whether this entry covers `seq` for `writer_id`.
    pub fn covers(&self, writer_id: &WriterId, seq: u64) -> bool {
        self.writer_id == *writer_id && self.start_commit_seq <= seq && seq <= self.end_commit_seq
    }
}

/// Source identity and writer lineage stored in directory key `Mbackup_identity`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceIdentity {
    pub db_uuid: DatabaseUuid,
    pub page_generation: u64,
    pub writer_id: WriterId,
    pub commit_seq: u64,
    pub lineage: Vec<WriterEntry>,
}

impl SourceIdentity {
    /// Return whether `writer_id` at `seq` is present in this source's lineage (or active writer).
    pub fn covers_writer_at(&self, writer_id: &WriterId, seq: u64) -> bool {
        if writer_id.is_zero() {
            return false;
        }
        if self.lineage.iter().any(|e| e.covers(writer_id, seq)) {
            return true;
        }
        if self.writer_id == *writer_id && seq <= self.commit_seq {
            return self
                .lineage
                .last()
                .is_some_and(|last| last.writer_id == *writer_id && last.start_commit_seq <= seq);
        }
        false
    }

    fn effective_with_commit(&self, seq: CommitSeq) -> SourceIdentity {
        let mut copy = self.clone();
        if seq.0 >= copy.commit_seq {
            copy.commit_seq = seq.0;
            if let Some(last) = copy.lineage.last_mut()
                && last.writer_id == copy.writer_id
                && last.end_commit_seq < seq.0
            {
                last.end_commit_seq = seq.0;
            }
        }
        copy
    }
}

/// Read [`SourceIdentity`] from a snapshot's directory tree (`None` if never recorded).
pub fn read_source_identity(snap: &Snapshot) -> Result<Option<SourceIdentity>> {
    match snap.directory().get(META_BACKUP_IDENTITY)? {
        None => Ok(None),
        Some(bytes) => {
            let mut id: SourceIdentity = serde_json::from_slice(&bytes)
                .map_err(|e| error::corrupt(format!("bad backup identity metadata: {e}")))?;
            // Reject identity belonging to a different container UUID (e.g. raw copy mismatch).
            if id.db_uuid != snap.db_uuid() {
                return Err(error::corrupt(
                    "backup identity database UUID does not match container superblock",
                ));
            }
            id = id.effective_with_commit(snap.commit_seq());
            Ok(Some(id))
        }
    }
}

/// Record a fresh random [`WriterId`] in the container's directory tree (called on writable open).
/// Closes any previous writer's commit span at the current `commit_seq`.
pub fn record_writable_open(container: &Container) -> Result<SourceIdentity> {
    let mut txn = container.begin_write()?;
    let base_sb = *txn.base_superblock();
    let dir = txn.directory_root();
    let existing = txn.get(dir, META_BACKUP_IDENTITY)?;
    let mut id = match existing {
        Some(bytes) => {
            let parsed: SourceIdentity = serde_json::from_slice(&bytes)
                .map_err(|e| error::corrupt(format!("bad backup identity metadata: {e}")))?;
            if parsed.db_uuid != base_sb.db_uuid {
                SourceIdentity {
                    db_uuid: base_sb.db_uuid,
                    page_generation: parsed.page_generation.saturating_add(1),
                    writer_id: WriterId::ZERO,
                    commit_seq: base_sb.commit_seq.0,
                    lineage: Vec::new(),
                }
            } else {
                parsed
            }
        }
        None => SourceIdentity {
            db_uuid: base_sb.db_uuid,
            page_generation: 0,
            writer_id: WriterId::ZERO,
            commit_seq: base_sb.commit_seq.0,
            lineage: Vec::new(),
        },
    };
    let next_seq = txn.commit_seq().0;
    if let Some(last) = id.lineage.last_mut()
        && last.end_commit_seq < base_sb.commit_seq.0
    {
        last.end_commit_seq = base_sb.commit_seq.0;
    }
    let writer_id = WriterId::random();
    id.writer_id = writer_id;
    id.commit_seq = next_seq;
    id.lineage.push(WriterEntry {
        writer_id,
        start_commit_seq: base_sb.commit_seq.0,
        end_commit_seq: next_seq,
    });
    if id.lineage.len() > MAX_LINEAGE_ENTRIES {
        let drop_n = id.lineage.len() - MAX_LINEAGE_ENTRIES;
        id.lineage.drain(0..drop_n);
    }
    let encoded = serde_json::to_vec(&id)
        .map_err(|e| PgError::internal(format!("failed to encode backup identity: {e}")))?;
    let new_dir = txn.put(dir, META_BACKUP_IDENTITY, &encoded)?.root;
    txn.set_directory_root(new_dir);
    let committed = txn.commit()?;
    id.commit_seq = committed.0;
    if let Some(last) = id.lineage.last_mut() {
        last.end_commit_seq = committed.0;
    }
    Ok(id)
}

/// Bump the container's `page_generation` (called after compaction so older incrementals/archives
/// are refused and trigger a full backup).
pub fn bump_page_generation(container: &Container) -> Result<SourceIdentity> {
    let mut txn = container.begin_write()?;
    let base_sb = *txn.base_superblock();
    let dir = txn.directory_root();
    let existing = txn.get(dir, META_BACKUP_IDENTITY)?;
    let mut id = match existing {
        Some(bytes) => serde_json::from_slice::<SourceIdentity>(&bytes)
            .map_err(|e| error::corrupt(format!("bad backup identity metadata: {e}")))?,
        None => {
            let w = WriterId::random();
            SourceIdentity {
                db_uuid: base_sb.db_uuid,
                page_generation: 0,
                writer_id: w,
                commit_seq: base_sb.commit_seq.0,
                lineage: vec![WriterEntry {
                    writer_id: w,
                    start_commit_seq: base_sb.commit_seq.0,
                    end_commit_seq: base_sb.commit_seq.0,
                }],
            }
        }
    };
    let prev_max = crate::wal::read_page_generation_kv(&txn.tree(dir))?;
    let next_gen = prev_max
        .checked_add(1)
        .ok_or_else(|| PgError::internal("page generation counter overflow"))?;
    let next_seq = txn.commit_seq().0;
    id.db_uuid = base_sb.db_uuid;
    id.page_generation = next_gen;
    let new_writer = WriterId::random();
    id.writer_id = new_writer;
    id.commit_seq = next_seq;
    // Compaction renumbers all page ids; reset lineage to the new generation's writer.
    id.lineage.clear();
    id.lineage.push(WriterEntry {
        writer_id: new_writer,
        start_commit_seq: next_seq,
        end_commit_seq: next_seq,
    });
    let encoded = serde_json::to_vec(&id)
        .map_err(|e| PgError::internal(format!("failed to encode backup identity: {e}")))?;
    let new_dir = txn.put(dir, META_BACKUP_IDENTITY, &encoded)?.root;
    txn.set_directory_root(new_dir);
    let wal_gen = crate::wal::read_page_generation_kv(&txn.tree(new_dir))?;
    txn.set_wal_page_generation(wal_gen);
    let committed = txn.commit()?;
    id.commit_seq = committed.0;
    if let Some(last) = id.lineage.last_mut() {
        last.end_commit_seq = committed.0;
    }
    Ok(id)
}

/// Update the active writer's `end_commit_seq` in `Mbackup_identity` to the current commit sequence.
/// Callers may invoke this before closing or checkpointing so a subsequent reopen preserves the
/// exact commit ceiling written by this writer.
pub fn checkpoint_writer_identity(container: &Container) -> Result<SourceIdentity> {
    let mut txn = container.begin_write()?;
    let dir = txn.directory_root();
    let Some(bytes) = txn.get(dir, META_BACKUP_IDENTITY)? else {
        drop(txn);
        return record_writable_open(container);
    };
    let mut id: SourceIdentity = serde_json::from_slice(&bytes)
        .map_err(|e| error::corrupt(format!("bad backup identity metadata: {e}")))?;
    let next_seq = txn.commit_seq().0;
    id.commit_seq = next_seq;
    if let Some(last) = id.lineage.last_mut()
        && last.writer_id == id.writer_id
    {
        last.end_commit_seq = next_seq;
    }
    let encoded = serde_json::to_vec(&id)
        .map_err(|e| PgError::internal(format!("failed to encode backup identity: {e}")))?;
    let new_dir = txn.put(dir, META_BACKUP_IDENTITY, &encoded)?.root;
    txn.set_directory_root(new_dir);
    let committed = txn.commit()?;
    id.commit_seq = committed.0;
    if let Some(last) = id.lineage.last_mut()
        && last.writer_id == id.writer_id
    {
        last.end_commit_seq = committed.0;
    }
    Ok(id)
}

// ---------------------------------------------------------------------------------------------
// Backup & archive metadata types
// ---------------------------------------------------------------------------------------------

/// Kind of backup stream stored in a `.pgbak` file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u32)]
pub enum BackupKind {
    Full = 1,
    Incremental = 2,
}

impl BackupKind {
    fn from_u32(v: u32) -> Option<BackupKind> {
        match v {
            1 => Some(BackupKind::Full),
            2 => Some(BackupKind::Incremental),
            _ => None,
        }
    }
}

/// Decoded 64-byte header of a `.pgbak` backup file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupHeader {
    pub version: u32,
    pub kind: BackupKind,
    pub base_page_count: u64,
    pub target_page_count: u64,
    pub base_commit_seq: u64,
    pub page_generation: u64,
    pub page_size: u32,
    pub flags: u32,
}

/// JSON metadata block inside a `.pgbak` backup file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupManifestMeta {
    pub db_uuid: DatabaseUuid,
    pub kind: BackupKind,
    pub writer_id: WriterId,
    pub page_generation: u64,
    pub commit_seq: u64,
    pub commit_lsn: u64,
    pub base_writer_id: Option<WriterId>,
    pub base_commit_seq: u64,
    pub base_page_count: u64,
    pub target_page_count: u64,
    pub created_unix_ms: u64,
    pub lineage: Vec<WriterEntry>,
}

/// Decoded 64-byte header of a `.pgarc` archive segment.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveHeader {
    pub version: u32,
    pub flags: u32,
    pub from_commit_seq: u64,
    pub to_commit_seq: u64,
    pub from_page_count: u64,
    pub to_page_count: u64,
    pub page_generation: u64,
    pub page_size: u32,
}

/// JSON metadata block inside a `.pgarc` archive segment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveSegmentMeta {
    pub segment_no: u64,
    pub db_uuid: DatabaseUuid,
    pub writer_id: WriterId,
    pub page_generation: u64,
    pub from_commit_seq: u64,
    pub to_commit_seq: u64,
    pub from_page_count: u64,
    pub to_page_count: u64,
    pub commit_lsn: u64,
    pub created_unix_ms: u64,
    pub lineage: Vec<WriterEntry>,
}

/// Options controlling [`write_backup`] and [`write_archive_segment`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackupOptions {
    pub sync: SyncMode,
    pub overwrite: bool,
    /// When taking an incremental backup, fall back to a full backup if the source diverged or
    /// changed page generation. Default `false` (fail loudly with SQLSTATE `55000`).
    pub fallback_full: bool,
    /// Optional explicit timestamp (Unix ms); defaults to wall clock.
    pub created_unix_ms: Option<u64>,
}

impl Default for BackupOptions {
    fn default() -> Self {
        BackupOptions {
            sync: SyncMode::Full,
            overwrite: false,
            fallback_full: false,
            created_unix_ms: None,
        }
    }
}

/// Result summary returned after writing a `.pgbak` backup file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupReport {
    pub path: PathBuf,
    pub kind: BackupKind,
    pub db_uuid: DatabaseUuid,
    pub writer_id: WriterId,
    pub page_generation: u64,
    pub base_commit_seq: u64,
    pub commit_seq: u64,
    pub commit_lsn: u64,
    pub base_page_count: u64,
    pub page_count: u64,
    pub pages_written: u64,
    pub pages_skipped_free: u64,
    pub file_len: u64,
    pub created_unix_ms: u64,
    pub fell_back_to_full: bool,
}

/// Result summary returned after writing a `.pgarc` archive segment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveReport {
    pub path: PathBuf,
    pub segment_no: u64,
    pub db_uuid: DatabaseUuid,
    pub writer_id: WriterId,
    pub page_generation: u64,
    pub from_commit_seq: u64,
    pub to_commit_seq: u64,
    pub commit_lsn: u64,
    pub from_page_count: u64,
    pub to_page_count: u64,
    pub pages_written: u64,
    pub pages_skipped_free: u64,
    pub file_len: u64,
    pub created_unix_ms: u64,
}

/// Point-in-time recovery target for [`restore_from_backups`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RecoveryTarget {
    /// Restore up to and including this commit LSN (`commit_seq * 4096`).
    Lsn(u64),
    /// Restore up to and including this Unix timestamp (milliseconds).
    TimestampUnixMs(u64),
    /// Restore up to and including this commit sequence.
    CommitSeq(CommitSeq),
}

impl RecoveryTarget {
    fn allows(&self, commit_seq: u64, commit_lsn: u64, created_unix_ms: u64) -> bool {
        match *self {
            RecoveryTarget::Lsn(t) => commit_lsn <= t,
            RecoveryTarget::TimestampUnixMs(t) => created_unix_ms <= t,
            RecoveryTarget::CommitSeq(t) => commit_seq <= t.0,
        }
    }
}

/// Options for [`restore_from_backups`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RestoreOptions {
    pub sync: SyncMode,
    pub overwrite: bool,
    pub verify: VerifyLevel,
    pub target: Option<RecoveryTarget>,
}

impl Default for RestoreOptions {
    fn default() -> Self {
        RestoreOptions {
            sync: SyncMode::Full,
            overwrite: false,
            verify: VerifyLevel::Full,
            target: None,
        }
    }
}

/// Result summary returned after restoring a `.pga` file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RestoreReport {
    pub path: PathBuf,
    pub db_uuid: DatabaseUuid,
    pub commit_seq: u64,
    pub commit_lsn: u64,
    pub page_count: u64,
    pub page_size: u32,
    pub page_generation: u64,
    pub pages_applied: u64,
    pub incrementals_applied: usize,
    pub archives_applied: usize,
    pub file_len: u64,
    pub verified: VerifyLevel,
}

// ---------------------------------------------------------------------------------------------
// pg_backup_start / pg_backup_stop pause-reclaim state
// ---------------------------------------------------------------------------------------------

/// Active exclusive/non-exclusive backup session tracked to pause reclaim (C5/C6 hook).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveBackup {
    pub label: String,
    pub start_lsn: u64,
    pub start_commit_seq: u64,
    pub started_unix_ms: u64,
}

#[path = "backup_registry.rs"]
mod registry;
#[cfg(test)]
pub(crate) use registry::is_backup_active_for;
pub(crate) use registry::{ActiveBackupGuard, try_begin_punch};
pub use registry::{is_backup_active, start_backup, stop_backup};

#[path = "backup_command.rs"]
mod command;
pub use command::{
    check_archive_command, format_lsn, parse_lsn, parse_timestamp_unix_ms, validate_lineage,
};

#[path = "backup_stream.rs"]
mod stream;

#[path = "backup_ops.rs"]
mod ops;
pub use ops::{
    read_archive_manifest, read_backup_manifest, verify_backup_file, write_archive_segment,
    write_backup,
};

#[path = "backup_restore.rs"]
mod restore;
pub use restore::restore_from_backups;

#[cfg(test)]
use crate::io::Vfs;
#[cfg(test)]
use pgarbor_common::{PageId, SqlState};
#[cfg(test)]
use std::path::Path;
#[cfg(test)]
use std::sync::Arc;

#[cfg(test)]
#[path = "backup_tests.rs"]
mod tests;
