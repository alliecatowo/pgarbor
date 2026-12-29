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
use crate::container::recovery::read_slots;
use crate::container::snapshot::Snapshot;
use crate::error;
use crate::format::consts::{
    file_len_for, is_valid_page_size, page_offset, slot_offset, PageKind, FEATURE_ENCRYPTED_PAGES,
    SUPERBLOCK_SLOT_SIZE,
};
use crate::format::page::decode_page;
use crate::format::superblock::{choose_slot, now_unix_ms, random_db_uuid, SlotStatus, Superblock};
use crate::io::{parent_dir, sibling_path, FileIo, LockMode, OpenMode, Vfs};
use crate::roots::RootResolver;
use pgarbor_common::{CommitSeq, DatabaseUuid, KvRead, PageId, PgError, Result, SqlState};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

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
/// Maximum metadata JSON length accepted when reading a stream (16 MiB).
const MAX_META_LEN: usize = 16 << 20;
/// Record tags inside the page stream section.
const RECORD_TAG_END: u8 = 0;
const RECORD_TAG_PAGE: u8 = 1;
/// Fixed width of a commit LSN step (matches `Container::commit_position`).
const LSN_STEP: u64 = SUPERBLOCK_SLOT_SIZE as u64;

/// Known PostgreSQL physical backup/archive tools refused in `archive_command` (SQLSTATE `0A000`).
const REFUSED_ARCHIVE_TOOLS: &[&str] = &[
    "pgbackrest",
    "wal-g",
    "wal-e",
    "barman",
    "barman-wal-archive",
    "pg_basebackup",
    "pg_receivewal",
    "pg_receivexlog",
    "pg_archivecleanup",
    "pg_rewind",
    "pg_probackup",
    "pghoard",
    "repmgr",
    "patroni",
];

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
    let next_seq = txn.commit_seq().0;
    id.db_uuid = base_sb.db_uuid;
    id.page_generation = id.page_generation.saturating_add(1);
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

fn backup_registry() -> &'static Mutex<Vec<ActiveBackup>> {
    static REG: OnceLock<Mutex<Vec<ActiveBackup>>> = OnceLock::new();
    REG.get_or_init(|| Mutex::new(Vec::new()))
}

/// Begin tracking a live backup (pauses reclaim until [`stop_backup`] is called).
pub fn start_backup(label: &str, snap: &Snapshot) -> ActiveBackup {
    let entry = ActiveBackup {
        label: label.to_string(),
        start_lsn: snap.commit_seq().0.saturating_mul(LSN_STEP),
        start_commit_seq: snap.commit_seq().0,
        started_unix_ms: now_unix_ms(),
    };
    let mut reg = backup_registry().lock().unwrap_or_else(|e| e.into_inner());
    reg.push(entry.clone());
    entry
}

/// End a live backup previously started with [`start_backup`].
pub fn stop_backup(label: &str) -> Option<ActiveBackup> {
    let mut reg = backup_registry().lock().unwrap_or_else(|e| e.into_inner());
    let pos = reg.iter().rposition(|b| b.label == label)?;
    Some(reg.remove(pos))
}

/// Whether at least one live backup is currently active (reclaim must pause while true).
pub fn is_backup_active() -> bool {
    let reg = backup_registry().lock().unwrap_or_else(|e| e.into_inner());
    !reg.is_empty()
}

// ---------------------------------------------------------------------------------------------
// Archive command safety check (refuse known PostgreSQL physical archive tools)
// ---------------------------------------------------------------------------------------------

/// Validate `archive_command`, refusing known PostgreSQL physical archive/backup tools with
/// SQLSTATE `0A000`.
pub fn check_archive_command(cmd: &str) -> Result<()> {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    for segment in split_shell_segments(trimmed) {
        let mut tokens = split_shell_tokens(segment);
        // Skip leading environment variable assignments like `FOO=bar` and `env`/`sudo`/`exec`.
        let mut idx = 0usize;
        while idx < tokens.len() {
            let raw = strip_quotes(tokens[idx]);
            if is_env_assignment(raw) {
                idx += 1;
                continue;
            }
            let base = basename_lower(raw);
            if matches!(base.as_str(), "env" | "exec" | "nohup" | "nice" | "timeout") {
                idx += 1;
                continue;
            }
            if let Some(tool) = match_refused_tool(&base) {
                return Err(PgError::unimplemented(
                    "ARC-01",
                    format!(
                        "PostgreSQL physical archive tool \"{tool}\" is not supported in archive_command"
                    ),
                )
                .with_hint(
                    "PGArbor uses page-tail .pgarc archive segments. Use `pgarbor archive` instead.",
                ));
            }
            break;
        }
        // Also scan remaining tokens for exact executable invocations (e.g. `sh -c "wal-g ..."`).
        for tok in tokens.drain(idx..) {
            let unquoted = strip_quotes(tok);
            let base = basename_lower(unquoted);
            if let Some(tool) = match_refused_tool(&base) {
                return Err(PgError::unimplemented(
                    "ARC-01",
                    format!(
                        "PostgreSQL physical archive tool \"{tool}\" is not supported in archive_command"
                    ),
                )
                .with_hint(
                    "PGArbor uses page-tail .pgarc archive segments. Use `pgarbor archive` instead.",
                ));
            }
        }
    }
    Ok(())
}

fn match_refused_tool(name: &str) -> Option<&'static str> {
    let stripped = name.strip_suffix(".exe").unwrap_or(name);
    REFUSED_ARCHIVE_TOOLS.iter().copied().find(|&t| t == stripped)
}

fn split_shell_segments(cmd: &str) -> Vec<&str> {
    cmd.split([';', '|', '&', '\n']).collect()
}

fn split_shell_tokens(seg: &str) -> Vec<&str> {
    seg.split_whitespace().collect()
}

fn strip_quotes(tok: &str) -> &str {
    let tok = tok.trim();
    if let Some(inner) = tok.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        return inner;
    }
    if let Some(inner) = tok.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
        return inner;
    }
    tok
}

fn is_env_assignment(tok: &str) -> bool {
    let Some((k, _)) = tok.split_once('=') else {
        return false;
    };
    !k.is_empty() && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn basename_lower(tok: &str) -> String {
    let base = tok.rsplit(['/', '\\']).next().unwrap_or(tok);
    base.to_ascii_lowercase()
}

// ---------------------------------------------------------------------------------------------
// Target parsing helpers (LSN and ISO-8601 timestamp with offset)
// ---------------------------------------------------------------------------------------------

/// Parse a PostgreSQL LSN (`X/Y`, hex) or raw `u64` integer.
pub fn parse_lsn(s: &str) -> Result<u64> {
    let trimmed = s.trim();
    if let Some((hi_s, lo_s)) = trimmed.split_once('/') {
        let hi = u32::from_str_radix(hi_s.trim(), 16).map_err(|_| {
            PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("invalid LSN value \"{trimmed}\""),
            )
        })?;
        let lo = u32::from_str_radix(lo_s.trim(), 16).map_err(|_| {
            PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("invalid LSN value \"{trimmed}\""),
            )
        })?;
        Ok(((hi as u64) << 32) | lo as u64)
    } else {
        trimmed.parse::<u64>().map_err(|_| {
            PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("invalid LSN value \"{trimmed}\""),
            )
        })
    }
}

/// Format a `u64` LSN in PostgreSQL `X/Y` uppercase hex notation.
pub fn format_lsn(lsn: u64) -> String {
    format!("{:X}/{:X}", (lsn >> 32) as u32, lsn as u32)
}

/// Parse a Unix millisecond integer or an ISO-8601 timestamp WITH an explicit timezone offset
/// (`Z`, `+HH`, `+HH:MM`, `+HHMM`, `-HH:MM`, etc.). Bare local timestamps are refused.
pub fn parse_timestamp_unix_ms(s: &str) -> Result<u64> {
    let trimmed = s.trim();
    if let Ok(ms) = trimmed.parse::<u64>() {
        return Ok(ms);
    }
    let bad = || {
        PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("invalid recovery target timestamp \"{trimmed}\""),
        )
        .with_hint("Use an explicit timezone offset, e.g. 2026-12-23T10:14:05+00:00 or Unix ms.")
    };
    // Accept both 'T' and ' ' between date and time.
    let (date_s, rest) = trimmed
        .split_once(['T', 't', ' '])
        .ok_or_else(bad)?;
    let mut date_parts = date_s.split('-');
    let year: i64 = date_parts.next().and_then(|v| v.parse().ok()).ok_or_else(bad)?;
    let month: u32 = date_parts.next().and_then(|v| v.parse().ok()).ok_or_else(bad)?;
    let day: u32 = date_parts.next().and_then(|v| v.parse().ok()).ok_or_else(bad)?;
    if date_parts.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return Err(bad());
    }
    let (time_s, offset_secs) = split_time_and_offset(rest).ok_or_else(bad)?;
    let mut time_parts = time_s.split(':');
    let hour: u64 = time_parts.next().and_then(|v| v.parse().ok()).ok_or_else(bad)?;
    let min: u64 = time_parts.next().and_then(|v| v.parse().ok()).ok_or_else(bad)?;
    let sec_part = time_parts.next().ok_or_else(bad)?;
    if time_parts.next().is_some() || hour > 23 || min > 59 {
        return Err(bad());
    }
    let (sec_s, frac_ms) = match sec_part.split_once('.') {
        Some((s_str, frac_str)) => {
            let mut ms = 0u64;
            let mut place = 100u64;
            for b in frac_str.bytes() {
                if !b.is_ascii_digit() {
                    return Err(bad());
                }
                if place > 0 {
                    ms += (b - b'0') as u64 * place;
                    place /= 10;
                }
            }
            (s_str, ms)
        }
        None => (sec_part, 0u64),
    };
    let sec: u64 = sec_s.parse().map_err(|_| bad())?;
    if sec > 59 {
        return Err(bad());
    }
    let days = days_from_civil(year, month, day);
    let max_day = days_in_month(year, month);
    if day > max_day {
        return Err(bad());
    }
    let total_secs = days
        .checked_mul(86_400)
        .and_then(|d| d.checked_add((hour * 3600 + min * 60 + sec) as i64))
        .and_then(|t| t.checked_sub(offset_secs))
        .ok_or_else(bad)?;
    if total_secs < 0 {
        return Err(bad());
    }
    (total_secs as u64)
        .checked_mul(1000)
        .and_then(|m| m.checked_add(frac_ms))
        .ok_or_else(bad)
}

fn split_time_and_offset(s: &str) -> Option<(&str, i64)> {
    if let Some(t) = s.strip_suffix('Z').or_else(|| s.strip_suffix('z')) {
        return Some((t, 0));
    }
    let sign_pos = s.rfind(['+', '-'])?;
    let (time_s, off_s) = s.split_at(sign_pos);
    let sign: i64 = if off_s.starts_with('+') { 1 } else { -1 };
    let rest = &off_s[1..];
    let (hh, mm): (i64, i64) = if let Some((h, m)) = rest.split_once(':') {
        (h.parse().ok()?, m.parse().ok()?)
    } else if rest.len() == 2 {
        (rest.parse().ok()?, 0)
    } else if rest.len() == 4 {
        (rest[..2].parse().ok()?, rest[2..].parse().ok()?)
    } else {
        return None;
    };
    if hh > 23 || mm > 59 {
        return None;
    }
    Some((time_s, sign * (hh * 3600 + mm * 60)))
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Howard Hinnant's exact civil date to days since 1970-01-01.
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = month as i64;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + day as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

// ---------------------------------------------------------------------------------------------
// Divergence check
// ---------------------------------------------------------------------------------------------

/// Verify that `source` can safely extend a backup or archive segment recorded with `base`.
///
/// Fails with SQLSTATE `55000` (`OBJECT_NOT_IN_PREREQUISITE_STATE`) if:
/// - `db_uuid` differs,
/// - `page_generation` differs (e.g. compaction occurred),
/// - `source.commit_seq < base_commit_seq` (restored/rewound source), or
/// - `source` does not list `(base_writer_id, base_commit_seq)` in its writer lineage.
pub fn validate_lineage(
    source: &SourceIdentity,
    base_db_uuid: DatabaseUuid,
    base_page_generation: u64,
    base_writer_id: &WriterId,
    base_commit_seq: u64,
) -> Result<()> {
    if source.db_uuid != base_db_uuid {
        return Err(diverged_error(
            "source database UUID differs from base backup",
            "Take a full backup for the new database.",
        ));
    }
    if source.page_generation != base_page_generation {
        return Err(diverged_error(
            format!(
                "source page generation {} differs from base page generation {} (container was compacted or re-identified)",
                source.page_generation, base_page_generation
            ),
            "Take a full backup after compaction.",
        ));
    }
    if source.commit_seq < base_commit_seq {
        return Err(diverged_error(
            format!(
                "source commit sequence {} is behind base commit sequence {} (source appears restored or rewound)",
                source.commit_seq, base_commit_seq
            ),
            "Take a full backup from the restored database.",
        ));
    }
    if !source.covers_writer_at(base_writer_id, base_commit_seq) {
        return Err(diverged_error(
            format!(
                "source lineage does not contain writer {} at commit {} (source diverged)",
                base_writer_id.to_hex(),
                base_commit_seq
            ),
            "Take a full backup to establish a new backup lineage.",
        ));
    }
    Ok(())
}

fn diverged_error(reason: impl Into<String>, hint: &str) -> PgError {
    PgError::new(SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE, reason.into()).with_hint(hint)
}

// ---------------------------------------------------------------------------------------------
// Low-level stream header & framing codecs
// ---------------------------------------------------------------------------------------------

fn put_u32(buf: &mut [u8], off: usize, v: u32) {
    buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

fn put_u64(buf: &mut [u8], off: usize, v: u64) {
    buf[off..off + 8].copy_from_slice(&v.to_le_bytes());
}

fn get_bytes<const N: usize>(buf: &[u8], off: usize) -> Result<[u8; N]> {
    buf.get(off..off + N)
        .and_then(|s| <[u8; N]>::try_from(s).ok())
        .ok_or_else(|| error::corrupt(format!("truncated stream header at offset {off}")))
}

fn get_u32(buf: &[u8], off: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(get_bytes::<4>(buf, off)?))
}

fn get_u64(buf: &[u8], off: usize) -> Result<u64> {
    Ok(u64::from_le_bytes(get_bytes::<8>(buf, off)?))
}

fn encode_backup_header(h: &BackupHeader) -> Result<[u8; STREAM_HEADER_LEN]> {
    if !is_valid_page_size(h.page_size) {
        return Err(PgError::internal(format!("invalid page size {}", h.page_size)));
    }
    let mut b = [0u8; STREAM_HEADER_LEN];
    b[0..8].copy_from_slice(&BACKUP_MAGIC);
    put_u32(&mut b, 8, h.version);
    put_u32(&mut b, 12, h.kind as u32);
    put_u64(&mut b, 16, h.base_page_count);
    put_u64(&mut b, 24, h.target_page_count);
    put_u64(&mut b, 32, h.base_commit_seq);
    put_u64(&mut b, 40, h.page_generation);
    put_u32(&mut b, 48, h.page_size);
    put_u32(&mut b, 52, h.flags);
    // 56..60 reserved = 0
    let crc = crc32c::crc32c(&b[0..60]);
    put_u32(&mut b, 60, crc);
    Ok(b)
}

fn decode_backup_header(b: &[u8]) -> Result<BackupHeader> {
    if b.len() < STREAM_HEADER_LEN {
        return Err(error::corrupt("backup file is truncated before header end"));
    }
    if get_bytes::<8>(b, 0)? != BACKUP_MAGIC {
        return Err(error::corrupt("file is not a PGArbor backup (.pgbak)"));
    }
    let stored = get_u32(b, 60)?;
    let calc = crc32c::crc32c(&b[0..60]);
    if stored != calc {
        return Err(error::corrupt(format!(
            "backup header checksum failed: calculated {calc} but expected {stored}"
        )));
    }
    let version = get_u32(b, 8)?;
    if version != BACKUP_FORMAT_VERSION {
        return Err(error::corrupt(format!("unsupported backup format version {version}")));
    }
    let kind_raw = get_u32(b, 12)?;
    let kind = BackupKind::from_u32(kind_raw)
        .ok_or_else(|| error::corrupt(format!("unknown backup kind {kind_raw}")))?;
    let base_page_count = get_u64(b, 16)?;
    let target_page_count = get_u64(b, 24)?;
    let base_commit_seq = get_u64(b, 32)?;
    let page_generation = get_u64(b, 40)?;
    let page_size = get_u32(b, 48)?;
    let flags = get_u32(b, 52)?;
    let reserved = get_u32(b, 56)?;
    if flags != 0 || reserved != 0 {
        return Err(error::corrupt("unsupported backup header flags"));
    }
    if !is_valid_page_size(page_size) {
        return Err(error::corrupt(format!("invalid page size {page_size} in backup header")));
    }
    if target_page_count < base_page_count {
        return Err(error::corrupt("backup target page count is smaller than base page count"));
    }
    Ok(BackupHeader {
        version,
        kind,
        base_page_count,
        target_page_count,
        base_commit_seq,
        page_generation,
        page_size,
        flags,
    })
}

fn encode_archive_header(h: &ArchiveHeader) -> Result<[u8; STREAM_HEADER_LEN]> {
    if !is_valid_page_size(h.page_size) {
        return Err(PgError::internal(format!("invalid page size {}", h.page_size)));
    }
    let mut b = [0u8; STREAM_HEADER_LEN];
    b[0..8].copy_from_slice(&ARCHIVE_MAGIC);
    put_u32(&mut b, 8, h.version);
    put_u32(&mut b, 12, h.flags);
    put_u64(&mut b, 16, h.from_commit_seq);
    put_u64(&mut b, 24, h.to_commit_seq);
    put_u64(&mut b, 32, h.from_page_count);
    put_u64(&mut b, 40, h.to_page_count);
    put_u64(&mut b, 48, h.page_generation);
    put_u32(&mut b, 56, h.page_size);
    let crc = crc32c::crc32c(&b[0..60]);
    put_u32(&mut b, 60, crc);
    Ok(b)
}

fn decode_archive_header(b: &[u8]) -> Result<ArchiveHeader> {
    if b.len() < STREAM_HEADER_LEN {
        return Err(error::corrupt("archive segment is truncated before header end"));
    }
    if get_bytes::<8>(b, 0)? != ARCHIVE_MAGIC {
        return Err(error::corrupt("file is not a PGArbor archive segment (.pgarc)"));
    }
    let stored = get_u32(b, 60)?;
    let calc = crc32c::crc32c(&b[0..60]);
    if stored != calc {
        return Err(error::corrupt(format!(
            "archive header checksum failed: calculated {calc} but expected {stored}"
        )));
    }
    let version = get_u32(b, 8)?;
    if version != BACKUP_FORMAT_VERSION {
        return Err(error::corrupt(format!("unsupported archive format version {version}")));
    }
    let flags = get_u32(b, 12)?;
    if flags != 0 {
        return Err(error::corrupt("unsupported archive header flags"));
    }
    let from_commit_seq = get_u64(b, 16)?;
    let to_commit_seq = get_u64(b, 24)?;
    let from_page_count = get_u64(b, 32)?;
    let to_page_count = get_u64(b, 40)?;
    let page_generation = get_u64(b, 48)?;
    let page_size = get_u32(b, 56)?;
    if !is_valid_page_size(page_size) {
        return Err(error::corrupt(format!("invalid page size {page_size} in archive header")));
    }
    if to_commit_seq < from_commit_seq {
        return Err(error::corrupt("archive segment commit range is reversed"));
    }
    if to_page_count < from_page_count {
        return Err(error::corrupt("archive segment page range is reversed"));
    }
    Ok(ArchiveHeader {
        version,
        flags,
        from_commit_seq,
        to_commit_seq,
        from_page_count,
        to_page_count,
        page_generation,
        page_size,
    })
}

/// Sequential writer over a `FileIo`.
struct SeqWriter<'a> {
    file: &'a dyn FileIo,
    path: &'a Path,
    pos: u64,
}

impl<'a> SeqWriter<'a> {
    fn write_all(&mut self, bytes: &[u8]) -> Result<()> {
        self.file
            .write_all_at(self.pos, bytes)
            .map_err(|e| error::write_failed(self.path, &e))?;
        self.pos += bytes.len() as u64;
        Ok(())
    }
}

/// Sequential reader over a `FileIo`.
struct SeqReader<'a> {
    file: &'a dyn FileIo,
    path: &'a Path,
    pos: u64,
    total_len: u64,
}

impl<'a> SeqReader<'a> {
    fn read_exact(&mut self, buf: &mut [u8]) -> Result<()> {
        let end = self
            .pos
            .checked_add(buf.len() as u64)
            .ok_or_else(|| error::corrupt("stream read offset overflow"))?;
        if end > self.total_len {
            return Err(error::corrupt(format!(
                "stream file \"{}\" is truncated at offset {}",
                self.path.display(),
                self.pos
            )));
        }
        self.file
            .read_exact_at(self.pos, buf)
            .map_err(|e| error::read_failed(self.path, &e))?;
        self.pos = end;
        Ok(())
    }
}

fn write_meta_and_sb<T: Serialize>(
    w: &mut SeqWriter<'_>,
    meta: &T,
    sb: &Superblock,
) -> Result<()> {
    let meta_json = serde_json::to_vec(meta)
        .map_err(|e| PgError::internal(format!("failed to encode stream metadata: {e}")))?;
    if meta_json.len() > MAX_META_LEN {
        return Err(PgError::internal("stream metadata exceeds maximum size"));
    }
    let meta_len = meta_json.len() as u32;
    let meta_crc = crc32c::crc32c(&meta_json);
    w.write_all(&meta_len.to_le_bytes())?;
    w.write_all(&meta_json)?;
    w.write_all(&meta_crc.to_le_bytes())?;

    let sb_bytes = sb.encode()?;
    let sb_crc = crc32c::crc32c(&sb_bytes);
    w.write_all(&sb_bytes)?;
    w.write_all(&sb_crc.to_le_bytes())?;
    Ok(())
}

fn read_meta_and_sb<T: for<'de> Deserialize<'de>>(
    r: &mut SeqReader<'_>,
    path: &Path,
) -> Result<(T, Superblock)> {
    let mut len_buf = [0u8; 4];
    r.read_exact(&mut len_buf)?;
    let meta_len = u32::from_le_bytes(len_buf) as usize;
    if meta_len > MAX_META_LEN {
        return Err(error::corrupt(format!("stream metadata length {meta_len} exceeds limit")));
    }
    let mut meta_bytes = vec![0u8; meta_len];
    r.read_exact(&mut meta_bytes)?;
    let mut crc_buf = [0u8; 4];
    r.read_exact(&mut crc_buf)?;
    let stored_meta_crc = u32::from_le_bytes(crc_buf);
    let calc_meta_crc = crc32c::crc32c(&meta_bytes);
    if stored_meta_crc != calc_meta_crc {
        return Err(error::corrupt(format!(
            "stream metadata checksum failed: calculated {calc_meta_crc} but expected {stored_meta_crc}"
        )));
    }
    let meta: T = serde_json::from_slice(&meta_bytes)
        .map_err(|e| error::corrupt(format!("malformed stream metadata: {e}")))?;

    let mut sb_bytes = vec![0u8; SUPERBLOCK_SLOT_SIZE];
    r.read_exact(&mut sb_bytes)?;
    r.read_exact(&mut crc_buf)?;
    let stored_sb_crc = u32::from_le_bytes(crc_buf);
    let calc_sb_crc = crc32c::crc32c(&sb_bytes);
    if stored_sb_crc != calc_sb_crc {
        return Err(error::corrupt(format!(
            "stream superblock checksum failed: calculated {calc_sb_crc} but expected {stored_sb_crc}"
        )));
    }
    let sb = match Superblock::decode(&sb_bytes)? {
        SlotStatus::Valid(s) => s,
        other => {
            return Err(error::corrupt(format!(
                "invalid superblock in stream \"{}\": {}",
                path.display(),
                other.describe()
            )));
        }
    };
    Ok((meta, sb))
}

fn is_snapshot_encrypted(snap: &Snapshot, vfs: &dyn Vfs) -> bool {
    if vfs.is_encrypted() || (snap.superblock().feature_flags & FEATURE_ENCRYPTED_PAGES) != 0 {
        return true;
    }
    read_slots(snap.pager().file(), snap.pager().path())
        .map(|slots| {
            slots
                .iter()
                .any(|s| s.valid().is_some_and(|sb| (sb.feature_flags & FEATURE_ENCRYPTED_PAGES) != 0))
        })
        .unwrap_or(false)
}

fn ensure_backup_unencrypted(encrypted: bool) -> Result<()> {
    if encrypted {
        Err(PgError::unimplemented(
            "BACKUP-ENC",
            "backup, archive, and restore are unsupported on encrypted databases",
        ))
    } else {
        Ok(())
    }
}

/// Write every non-free page in `(from_exclusive + 1)..=to_inclusive` from `snap` into `w`.
/// Returns `(pages_written, pages_skipped_free)`.
fn write_page_tail(
    snap: &Snapshot,
    from_exclusive: u64,
    to_inclusive: u64,
    w: &mut SeqWriter<'_>,
) -> Result<(u64, u64)> {
    if snap.pager().deferred_page_count() > 0 {
        return Err(PgError::new(
            SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
            "cannot back up snapshot while unflushed deferred commits exist; call Container::flush_durable() first",
        ));
    }
    let ps = snap.superblock().page_size;
    let file = snap.pager().file();
    let max_commit = snap.commit_seq();
    let mut raw = vec![0u8; ps as usize];
    let mut hdr_buf = [0u8; 9];
    let mut written = 0u64;
    let mut skipped = 0u64;
    let mut running_crc = 0u32;

    for id_num in from_exclusive.saturating_add(1)..=to_inclusive {
        let id = PageId(id_num);
        if let Err(e) = file.read_exact_at(page_offset(ps, id), &mut raw) {
            return Err(if e.kind() == std::io::ErrorKind::UnexpectedEof {
                error::invalid_page(id, "page lies beyond end of file during backup")
            } else {
                error::read_failed(snap.pager().path(), &e)
            });
        }
        if raw.iter().all(|&b| b == 0) {
            skipped += 1;
            continue;
        }
        let decoded = decode_page(ps, id, &raw)?;
        if decoded.kind == PageKind::FreeList {
            skipped += 1;
            continue;
        }
        if decoded.commit_seq > max_commit {
            return Err(error::invalid_page(
                id,
                format!(
                    "page written by commit {}, newer than backup snapshot commit {}",
                    decoded.commit_seq.0, max_commit.0
                ),
            ));
        }
        let id_bytes = id_num.to_le_bytes();
        let rec_crc = crc32c::crc32c_append(crc32c::crc32c(&id_bytes), &raw);
        hdr_buf[0] = RECORD_TAG_PAGE;
        hdr_buf[1..9].copy_from_slice(&id_bytes);
        w.write_all(&hdr_buf)?;
        w.write_all(&raw)?;
        w.write_all(&rec_crc.to_le_bytes())?;
        running_crc = crc32c::crc32c_append(running_crc, &rec_crc.to_le_bytes());
        written += 1;
    }

    let mut trailer = [0u8; 13];
    trailer[0] = RECORD_TAG_END;
    let count_bytes = written.to_le_bytes();
    trailer[1..9].copy_from_slice(&count_bytes);
    let end_crc = crc32c::crc32c_append(running_crc, &count_bytes);
    trailer[9..13].copy_from_slice(&end_crc.to_le_bytes());
    w.write_all(&trailer)?;
    Ok((written, skipped))
}

/// Read, verify, and apply every page record in `r` into `dest` (if `Some`), checking page ids lie
/// within `(from_exclusive + 1)..=to_inclusive`. Returns the number of page records verified.
fn consume_page_records(
    r: &mut SeqReader<'_>,
    ps: u32,
    from_exclusive: u64,
    to_inclusive: u64,
    max_commit: CommitSeq,
    dest: Option<(&dyn FileIo, &Path)>,
) -> Result<u64> {
    let mut tag = [0u8; 1];
    let mut id_buf = [0u8; 8];
    let mut crc_buf = [0u8; 4];
    let mut raw = vec![0u8; ps as usize];
    let mut count = 0u64;
    let mut running_crc = 0u32;

    loop {
        r.read_exact(&mut tag)?;
        match tag[0] {
            RECORD_TAG_PAGE => {
                r.read_exact(&mut id_buf)?;
                let id_num = u64::from_le_bytes(id_buf);
                if id_num <= from_exclusive || id_num > to_inclusive {
                    return Err(error::corrupt(format!(
                        "stream page id {id_num} outside declared range ({from_exclusive}, {to_inclusive}]"
                    )));
                }
                r.read_exact(&mut raw)?;
                r.read_exact(&mut crc_buf)?;
                let stored_crc = u32::from_le_bytes(crc_buf);
                let calc_crc = crc32c::crc32c_append(crc32c::crc32c(&id_buf), &raw);
                if stored_crc != calc_crc {
                    return Err(error::corrupt(format!(
                        "stream checksum failed for page {id_num}: calculated {calc_crc} but expected {stored_crc}"
                    )));
                }
                let decoded = decode_page(ps, PageId(id_num), &raw)?;
                if decoded.commit_seq > max_commit {
                    return Err(error::corrupt(format!(
                        "stream page {id_num} has commit sequence {} newer than superblock commit {}",
                        decoded.commit_seq.0, max_commit.0
                    )));
                }
                if let Some((out_file, out_path)) = dest {
                    out_file
                        .write_all_at(page_offset(ps, PageId(id_num)), &raw)
                        .map_err(|e| error::write_failed(out_path, &e))?;
                }
                running_crc = crc32c::crc32c_append(running_crc, &calc_crc.to_le_bytes());
                count += 1;
            }
            RECORD_TAG_END => {
                let mut count_buf = [0u8; 8];
                r.read_exact(&mut count_buf)?;
                let expected_count = u64::from_le_bytes(count_buf);
                r.read_exact(&mut crc_buf)?;
                let stored_end_crc = u32::from_le_bytes(crc_buf);
                let calc_end_crc = crc32c::crc32c_append(running_crc, &count_buf);
                if expected_count != count {
                    return Err(error::corrupt(format!(
                        "stream page count mismatch: header says {expected_count} but saw {count}"
                    )));
                }
                if stored_end_crc != calc_end_crc {
                    return Err(error::corrupt("stream trailer checksum mismatch"));
                }
                if r.pos != r.total_len {
                    return Err(error::corrupt("unexpected trailing bytes after end of stream"));
                }
                return Ok(count);
            }
            other => {
                return Err(error::corrupt(format!("unknown stream record tag {other}")));
            }
        }
    }
}

/// Atomically create a new temp file alongside `dest`, call `write_fn`, sync, and rename.
fn atomic_write_file<T>(
    vfs: &dyn Vfs,
    dest: &Path,
    opts: &BackupOptions,
    write_fn: impl FnOnce(&dyn FileIo, &Path) -> Result<(T, u64)>,
) -> Result<(T, u64)> {
    if !opts.overwrite && vfs.exists(dest).map_err(|e| error::open_failed(dest, &e))? {
        return Err(error::open_failed(
            dest,
            &std::io::Error::from(std::io::ErrorKind::AlreadyExists),
        ));
    }
    let tmp = sibling_path(dest, BACKUP_TEMP_SUFFIX);
    let file = vfs
        .open(&tmp, OpenMode::CreateNew)
        .map_err(|e| error::open_failed(&tmp, &e))?;
    let outcome = write_fn(file.as_ref(), &tmp).and_then(|res| {
        if opts.sync == SyncMode::Full {
            file.sync_all().map_err(|e| error::fsync_failed(&tmp, &e))?;
        }
        Ok(res)
    });
    let (value, len) = match outcome {
        Ok(v) => v,
        Err(e) => {
            drop(file);
            let _ = vfs.remove_file(&tmp);
            return Err(e);
        }
    };
    let pub_res = if opts.overwrite {
        vfs.rename(&tmp, dest)
    } else {
        vfs.rename_noreplace(&tmp, dest)
    };
    if let Err(e) = pub_res {
        drop(file);
        let _ = vfs.remove_file(&tmp);
        return Err(if e.kind() == std::io::ErrorKind::AlreadyExists {
            error::open_failed(dest, &e)
        } else {
            error::rename_failed(&tmp, dest, &e)
        });
    }
    if opts.sync == SyncMode::Full {
        let dir = parent_dir(dest);
        vfs.sync_dir(&dir).map_err(|e| error::fsync_failed(&dir, &e))?;
    }
    drop(file);
    Ok((value, len))
}

// ---------------------------------------------------------------------------------------------
// Public reading / inspection helpers
// ---------------------------------------------------------------------------------------------

/// Read and validate only the header, metadata, and superblock of a `.pgbak` file.
pub fn read_backup_manifest(
    vfs: &dyn Vfs,
    path: &Path,
) -> Result<(BackupHeader, BackupManifestMeta, Superblock)> {
    let file = vfs
        .open(path, OpenMode::ReadOnly)
        .map_err(|e| error::open_failed(path, &e))?;
    let total_len = file.len().map_err(|e| error::read_failed(path, &e))?;
    let mut r = SeqReader { file: file.as_ref(), path, pos: 0, total_len };
    let mut hdr_buf = [0u8; STREAM_HEADER_LEN];
    r.read_exact(&mut hdr_buf)?;
    let header = decode_backup_header(&hdr_buf)?;
    let (meta, sb) = read_meta_and_sb::<BackupManifestMeta>(&mut r, path)?;
    if meta.kind != header.kind
        || meta.page_generation != header.page_generation
        || meta.base_page_count != header.base_page_count
        || meta.target_page_count != header.target_page_count
        || meta.base_commit_seq != header.base_commit_seq
        || sb.page_size != header.page_size
        || sb.page_count != header.target_page_count
        || sb.commit_seq.0 != meta.commit_seq
        || sb.db_uuid != meta.db_uuid
    {
        return Err(error::corrupt(format!(
            "backup manifest header/metadata mismatch in \"{}\"",
            path.display()
        )));
    }
    Ok((header, meta, sb))
}

/// Read and validate only the header, metadata, and superblock of a `.pgarc` segment.
pub fn read_archive_manifest(
    vfs: &dyn Vfs,
    path: &Path,
) -> Result<(ArchiveHeader, ArchiveSegmentMeta, Superblock)> {
    let file = vfs
        .open(path, OpenMode::ReadOnly)
        .map_err(|e| error::open_failed(path, &e))?;
    let total_len = file.len().map_err(|e| error::read_failed(path, &e))?;
    let mut r = SeqReader { file: file.as_ref(), path, pos: 0, total_len };
    let mut hdr_buf = [0u8; STREAM_HEADER_LEN];
    r.read_exact(&mut hdr_buf)?;
    let header = decode_archive_header(&hdr_buf)?;
    let (meta, sb) = read_meta_and_sb::<ArchiveSegmentMeta>(&mut r, path)?;
    if meta.page_generation != header.page_generation
        || meta.from_commit_seq != header.from_commit_seq
        || meta.to_commit_seq != header.to_commit_seq
        || meta.from_page_count != header.from_page_count
        || meta.to_page_count != header.to_page_count
        || sb.page_size != header.page_size
        || sb.page_count != header.to_page_count
        || sb.commit_seq.0 != meta.to_commit_seq
        || sb.db_uuid != meta.db_uuid
    {
        return Err(error::corrupt(format!(
            "archive segment header/metadata mismatch in \"{}\"",
            path.display()
        )));
    }
    Ok((header, meta, sb))
}

/// Verify every header, checksum, page, and trailer in a `.pgbak` file.
pub fn verify_backup_file(vfs: &dyn Vfs, path: &Path) -> Result<(BackupManifestMeta, u64)> {
    let file = vfs
        .open(path, OpenMode::ReadOnly)
        .map_err(|e| error::open_failed(path, &e))?;
    let total_len = file.len().map_err(|e| error::read_failed(path, &e))?;
    let mut r = SeqReader { file: file.as_ref(), path, pos: 0, total_len };
    let mut hdr_buf = [0u8; STREAM_HEADER_LEN];
    r.read_exact(&mut hdr_buf)?;
    let header = decode_backup_header(&hdr_buf)?;
    let (meta, sb) = read_meta_and_sb::<BackupManifestMeta>(&mut r, path)?;
    let count = consume_page_records(
        &mut r,
        header.page_size,
        header.base_page_count,
        header.target_page_count,
        sb.commit_seq,
        None,
    )?;
    Ok((meta, count))
}

// ---------------------------------------------------------------------------------------------
// Writing backups & archive segments
// ---------------------------------------------------------------------------------------------

/// Write a full or incremental `.pgbak` backup of `snap` to `dest`.
///
/// When `incremental_from` is `Some(base_path)`:
/// - The source's [`SourceIdentity`] is validated against the base backup's `db_uuid`,
///   `page_generation`, `writer_id`, and `commit_seq`.
/// - If validation fails and `opts.fallback_full` is `false`, returns SQLSTATE `55000`.
/// - If validation fails and `opts.fallback_full` is `true`, writes a full backup instead and
///   sets `BackupReport::fell_back_to_full = true`.
pub fn write_backup(
    vfs: Arc<dyn Vfs>,
    snap: &Snapshot,
    dest: &Path,
    incremental_from: Option<&Path>,
    opts: &BackupOptions,
) -> Result<BackupReport> {
    ensure_backup_unencrypted(is_snapshot_encrypted(snap, vfs.as_ref()))?;
    if snap.pager().deferred_page_count() > 0 {
        return Err(PgError::new(
            SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
            "cannot back up snapshot while unflushed deferred commits exist; call Container::flush_durable() first",
        ));
    }
    let sb = *snap.superblock();
    let src_id = read_source_identity(snap)?;
    let created_unix_ms = opts.created_unix_ms.unwrap_or_else(now_unix_ms);

    let mut kind = BackupKind::Full;
    let mut base_page_count = 0u64;
    let mut base_commit_seq = 0u64;
    let mut base_writer_id: Option<WriterId> = None;
    let mut fell_back_to_full = false;

    if let Some(base_path) = incremental_from {
        let (_base_hdr, base_meta, _base_sb) = read_backup_manifest(vfs.as_ref(), base_path)?;
        let compat = match src_id.as_ref() {
            Some(id) => validate_lineage(
                id,
                base_meta.db_uuid,
                base_meta.page_generation,
                &base_meta.writer_id,
                base_meta.commit_seq,
            ),
            None => Err(diverged_error(
                "source container has no recorded writer identity for incremental backup",
                "Record a writer identity via writable open or run a full backup.",
            )),
        };
        match compat {
            Ok(()) => {
                kind = BackupKind::Incremental;
                base_page_count = base_meta.target_page_count;
                base_commit_seq = base_meta.commit_seq;
                base_writer_id = Some(base_meta.writer_id);
            }
            Err(e) if opts.fallback_full && e.sqlstate == SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE => {
                fell_back_to_full = true;
            }
            Err(e) => return Err(e),
        }
    }

    let (page_generation, writer_id, lineage) = match src_id {
        Some(id) => (id.page_generation, id.writer_id, id.lineage),
        None => (0, WriterId::ZERO, Vec::new()),
    };

    let header = BackupHeader {
        version: BACKUP_FORMAT_VERSION,
        kind,
        base_page_count,
        target_page_count: sb.page_count,
        base_commit_seq,
        page_generation,
        page_size: sb.page_size,
        flags: 0,
    };
    let meta = BackupManifestMeta {
        db_uuid: sb.db_uuid,
        kind,
        writer_id,
        page_generation,
        commit_seq: sb.commit_seq.0,
        commit_lsn: sb.commit_seq.0.saturating_mul(LSN_STEP),
        base_writer_id,
        base_commit_seq,
        base_page_count,
        target_page_count: sb.page_count,
        created_unix_ms,
        lineage,
    };
    let hdr_bytes = encode_backup_header(&header)?;

    let ((pages_written, pages_skipped_free), file_len) =
        atomic_write_file(vfs.as_ref(), dest, opts, |file, tmp_path| {
            let mut w = SeqWriter { file, path: tmp_path, pos: 0 };
            w.write_all(&hdr_bytes)?;
            write_meta_and_sb(&mut w, &meta, &sb)?;
            let counts = write_page_tail(snap, base_page_count, sb.page_count, &mut w)?;
            Ok((counts, w.pos))
        })?;

    Ok(BackupReport {
        path: dest.to_path_buf(),
        kind,
        db_uuid: sb.db_uuid,
        writer_id,
        page_generation,
        base_commit_seq,
        commit_seq: sb.commit_seq.0,
        commit_lsn: meta.commit_lsn,
        base_page_count,
        page_count: sb.page_count,
        pages_written,
        pages_skipped_free,
        file_len,
        created_unix_ms,
        fell_back_to_full,
    })
}

/// Write a `.pgarc` archive segment capturing all non-free pages added after `prev_segment` (or
/// from page 1 when `prev_segment` is `None`). Validates writer lineage and page generation when
/// extending a previous segment.
pub fn write_archive_segment(
    vfs: Arc<dyn Vfs>,
    snap: &Snapshot,
    dest: &Path,
    prev_segment: Option<&Path>,
    segment_no: u64,
    opts: &BackupOptions,
) -> Result<ArchiveReport> {
    ensure_backup_unencrypted(is_snapshot_encrypted(snap, vfs.as_ref()))?;
    if snap.pager().deferred_page_count() > 0 {
        return Err(PgError::new(
            SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
            "cannot archive snapshot while unflushed deferred commits exist; call Container::flush_durable() first",
        ));
    }
    let sb = *snap.superblock();
    let src_id = read_source_identity(snap)?;
    let created_unix_ms = opts.created_unix_ms.unwrap_or_else(now_unix_ms);

    let (from_commit_seq, from_page_count) = if let Some(prev_path) = prev_segment {
        let (_prev_hdr, prev_meta, _prev_sb) = read_archive_manifest(vfs.as_ref(), prev_path)?;
        match src_id.as_ref() {
            Some(id) => validate_lineage(
                id,
                prev_meta.db_uuid,
                prev_meta.page_generation,
                &prev_meta.writer_id,
                prev_meta.to_commit_seq,
            )?,
            None => {
                return Err(diverged_error(
                    "source container has no recorded writer identity for archive extension",
                    "Record a writer identity via writable open before extending an archive chain.",
                ));
            }
        }
        (prev_meta.to_commit_seq, prev_meta.to_page_count)
    } else {
        (0, 0)
    };

    let (page_generation, writer_id, lineage) = match src_id {
        Some(id) => (id.page_generation, id.writer_id, id.lineage),
        None => (0, WriterId::ZERO, Vec::new()),
    };

    let header = ArchiveHeader {
        version: BACKUP_FORMAT_VERSION,
        flags: 0,
        from_commit_seq,
        to_commit_seq: sb.commit_seq.0,
        from_page_count,
        to_page_count: sb.page_count,
        page_generation,
        page_size: sb.page_size,
    };
    let meta = ArchiveSegmentMeta {
        segment_no,
        db_uuid: sb.db_uuid,
        writer_id,
        page_generation,
        from_commit_seq,
        to_commit_seq: sb.commit_seq.0,
        from_page_count,
        to_page_count: sb.page_count,
        commit_lsn: sb.commit_seq.0.saturating_mul(LSN_STEP),
        created_unix_ms,
        lineage,
    };
    let hdr_bytes = encode_archive_header(&header)?;

    let ((pages_written, pages_skipped_free), file_len) =
        atomic_write_file(vfs.as_ref(), dest, opts, |file, tmp_path| {
            let mut w = SeqWriter { file, path: tmp_path, pos: 0 };
            w.write_all(&hdr_bytes)?;
            write_meta_and_sb(&mut w, &meta, &sb)?;
            let counts = write_page_tail(snap, from_page_count, sb.page_count, &mut w)?;
            Ok((counts, w.pos))
        })?;

    Ok(ArchiveReport {
        path: dest.to_path_buf(),
        segment_no,
        db_uuid: sb.db_uuid,
        writer_id,
        page_generation,
        from_commit_seq,
        to_commit_seq: sb.commit_seq.0,
        commit_lsn: meta.commit_lsn,
        from_page_count,
        to_page_count: sb.page_count,
        pages_written,
        pages_skipped_free,
        file_len,
        created_unix_ms,
    })
}

// ---------------------------------------------------------------------------------------------
// Restore & PITR
// ---------------------------------------------------------------------------------------------

/// Rebuild a verified `.pga` file from a full backup, optional incremental backup chain, and
/// optional `.pgarc` archive segments up to `opts.target` (PITR).
///
/// The destination is written to a temp file, verified with `doctor::verify::verify_file` at
/// `opts.verify` using `resolver`, and atomically published only if verification passes.
pub fn restore_from_backups(
    vfs: Arc<dyn Vfs>,
    dest: &Path,
    full_backup: &Path,
    incrementals: &[PathBuf],
    archives: &[PathBuf],
    resolver: &dyn RootResolver,
    opts: &RestoreOptions,
) -> Result<RestoreReport> {
    ensure_backup_unencrypted(vfs.is_encrypted())?;
    if !opts.overwrite && vfs.exists(dest).map_err(|e| error::open_failed(dest, &e))? {
        return Err(error::open_failed(
            dest,
            &std::io::Error::from(std::io::ErrorKind::AlreadyExists),
        ));
    }

    // Validate the full backup header first so target checks fail before creating output files.
    let (full_hdr, full_meta, full_sb) = read_backup_manifest(vfs.as_ref(), full_backup)?;
    ensure_backup_unencrypted((full_sb.feature_flags & FEATURE_ENCRYPTED_PAGES) != 0)?;
    if full_hdr.kind != BackupKind::Full {
        return Err(error::corrupt(format!(
            "base backup \"{}\" is not a full backup",
            full_backup.display()
        )));
    }
    if let Some(target) = opts.target
        && !target.allows(full_meta.commit_seq, full_meta.commit_lsn, full_meta.created_unix_ms)
    {
        return Err(PgError::new(
            SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
            "recovery target is earlier than the base full backup",
        ));
    }

    // Pre-read archive manifests so segments can be applied in commit order.
    let mut ordered_archives: Vec<(u64, u64, PathBuf)> = Vec::with_capacity(archives.len());
    for seg_path in archives {
        let (hdr, _meta, seg_sb) = read_archive_manifest(vfs.as_ref(), seg_path)?;
        ensure_backup_unencrypted((seg_sb.feature_flags & FEATURE_ENCRYPTED_PAGES) != 0)?;
        ordered_archives.push((hdr.from_commit_seq, hdr.to_commit_seq, seg_path.clone()));
    }
    ordered_archives.sort_by_key(|(from, to, _)| (*from, *to));

    let tmp = sibling_path(dest, BACKUP_TEMP_SUFFIX);
    let out_file = vfs
        .open(&tmp, OpenMode::CreateNew)
        .map_err(|e| error::open_failed(&tmp, &e))?;

    let build = (|| -> Result<(Superblock, u64, u64, usize, usize)> {
        out_file
            .try_lock(LockMode::Exclusive)
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::WouldBlock {
                    error::locked(&tmp)
                } else {
                    error::open_failed(&tmp, &e)
                }
            })?;

        let (mut cur_sb, mut cur_meta, mut pages_applied) =
            apply_backup_file(vfs.as_ref(), full_backup, out_file.as_ref(), &tmp, None)?;
        let mut cur_page_count = cur_sb.page_count;
        let ps = cur_sb.page_size;
        let mut inc_applied = 0usize;
        let mut arc_applied = 0usize;
        let mut target_reached = false;

        // Track cumulative writer lineage as each step is applied.
        let mut lineage_map: BTreeMap<(u64, u64), WriterEntry> = BTreeMap::new();
        for e in &cur_meta.lineage {
            lineage_map.insert((e.start_commit_seq, e.end_commit_seq), *e);
        }

        for inc_path in incrementals {
            let (inc_hdr, inc_meta, inc_sb) = read_backup_manifest(vfs.as_ref(), inc_path)?;
            ensure_backup_unencrypted((inc_sb.feature_flags & FEATURE_ENCRYPTED_PAGES) != 0)?;
            if inc_hdr.kind != BackupKind::Incremental {
                return Err(error::corrupt(format!(
                    "\"{}\" is not an incremental backup",
                    inc_path.display()
                )));
            }
            if inc_meta.db_uuid != cur_meta.db_uuid {
                return Err(diverged_error(
                    format!("incremental backup \"{}\" belongs to a different database", inc_path.display()),
                    "Only apply incremental backups from the same lineage.",
                ));
            }
            if inc_meta.page_generation != cur_meta.page_generation {
                return Err(diverged_error(
                    format!(
                        "incremental backup \"{}\" page generation {} does not match base generation {}",
                        inc_path.display(),
                        inc_meta.page_generation,
                        cur_meta.page_generation
                    ),
                    "Use a full backup taken after compaction.",
                ));
            }
            if let Some(target) = opts.target
                && !target.allows(inc_meta.commit_seq, inc_meta.commit_lsn, inc_meta.created_unix_ms)
            {
                target_reached = true;
                break;
            }
            if inc_meta.base_commit_seq != cur_meta.commit_seq
                || inc_meta.base_page_count != cur_page_count
            {
                return Err(diverged_error(
                    format!(
                        "incremental backup \"{}\" expects base (commit {}, page_count {}), but current state is (commit {}, page_count {})",
                        inc_path.display(),
                        inc_meta.base_commit_seq,
                        inc_meta.base_page_count,
                        cur_meta.commit_seq,
                        cur_page_count
                    ),
                    "Apply incremental backups in exact chain order with no gaps.",
                ));
            }
            if let Some(expected_writer) = inc_meta.base_writer_id
                && expected_writer != cur_meta.writer_id
            {
                return Err(diverged_error(
                    format!(
                        "incremental backup \"{}\" expects base writer {}, but current state has writer {}",
                        inc_path.display(),
                        expected_writer.to_hex(),
                        cur_meta.writer_id.to_hex()
                    ),
                    "Do not mix incremental backups from diverged histories.",
                ));
            }
            let (next_sb, next_meta, applied) =
                apply_backup_file(vfs.as_ref(), inc_path, out_file.as_ref(), &tmp, Some(ps))?;
            cur_sb = next_sb;
            cur_meta = next_meta;
            cur_page_count = cur_sb.page_count;
            pages_applied += applied;
            inc_applied += 1;
            for e in &cur_meta.lineage {
                lineage_map.insert((e.start_commit_seq, e.end_commit_seq), *e);
            }
        }

        if !target_reached {
            for (_from_seq, to_seq, seg_path) in &ordered_archives {
                let (hdr, meta, _sb) = read_archive_manifest(vfs.as_ref(), seg_path)?;
                if meta.db_uuid != cur_meta.db_uuid {
                    return Err(diverged_error(
                        format!("archive segment \"{}\" belongs to a different database", seg_path.display()),
                        "Remove segments belonging to other databases.",
                    ));
                }
                if meta.page_generation != cur_meta.page_generation {
                    return Err(diverged_error(
                        format!(
                            "archive segment \"{}\" page generation {} does not match restored generation {}",
                            seg_path.display(),
                            meta.page_generation,
                            cur_meta.page_generation
                        ),
                        "Do not apply archive segments across a compaction boundary.",
                    ));
                }
                if *to_seq <= cur_meta.commit_seq {
                    continue;
                }
                if let Some(target) = opts.target
                    && !target.allows(meta.to_commit_seq, meta.commit_lsn, meta.created_unix_ms)
                {
                    break;
                }
                if hdr.from_commit_seq > cur_meta.commit_seq {
                    return Err(diverged_error(
                        format!(
                            "archive gap before \"{}\": segment starts at commit {}, restored state is at commit {}",
                            seg_path.display(),
                            hdr.from_commit_seq,
                            cur_meta.commit_seq
                        ),
                        "Provide all intermediate .pgarc segments.",
                    ));
                }
                if hdr.from_page_count > cur_page_count {
                    return Err(diverged_error(
                        format!(
                            "archive page gap before \"{}\": segment starts after page {}, restored state ends at page {}",
                            seg_path.display(),
                            hdr.from_page_count,
                            cur_page_count
                        ),
                        "Provide all intermediate .pgarc segments.",
                    ));
                }
                // Check lineage continuity when the segment carries a writer id.
                if !cur_meta.writer_id.is_zero() && !meta.writer_id.is_zero() {
                    let seg_identity = SourceIdentity {
                        db_uuid: meta.db_uuid,
                        page_generation: meta.page_generation,
                        writer_id: meta.writer_id,
                        commit_seq: meta.to_commit_seq,
                        lineage: meta.lineage.clone(),
                    };
                    if let Err(e) = validate_lineage(
                        &seg_identity,
                        cur_meta.db_uuid,
                        cur_meta.page_generation,
                        &cur_meta.writer_id,
                        cur_meta.commit_seq,
                    ) {
                        return Err(e);
                    }
                }
                let (next_sb, next_meta, applied) =
                    apply_archive_file(vfs.as_ref(), seg_path, out_file.as_ref(), &tmp, ps)?;
                cur_sb = next_sb;
                cur_meta.commit_seq = next_meta.to_commit_seq;
                cur_meta.commit_lsn = next_meta.commit_lsn;
                cur_meta.writer_id = next_meta.writer_id;
                cur_meta.created_unix_ms = next_meta.created_unix_ms;
                cur_page_count = cur_sb.page_count;
                pages_applied += applied;
                arc_applied += 1;
            }
        }

        // Finalize file length and dual superblock slots.
        let final_len = file_len_for(ps, cur_sb.page_count);
        out_file
            .set_len(final_len)
            .map_err(|e| error::truncate_failed(&tmp, final_len, &e))?;
        if opts.sync == SyncMode::Full {
            out_file
                .sync_data()
                .map_err(|e| error::fsync_failed(&tmp, &e))?;
        }
        let slot0 = cur_sb.encode()?;
        out_file
            .write_all_at(slot_offset(0), &slot0)
            .map_err(|e| error::write_failed(&tmp, &e))?;
        let zeros = vec![0u8; SUPERBLOCK_SLOT_SIZE];
        out_file
            .write_all_at(slot_offset(1), &zeros)
            .map_err(|e| error::write_failed(&tmp, &e))?;
        if opts.sync == SyncMode::Full {
            out_file
                .sync_all()
                .map_err(|e| error::fsync_failed(&tmp, &e))?;
        }
        Ok((cur_sb, pages_applied, final_len, inc_applied, arc_applied))
    })();

    let (final_sb, pages_applied, file_len, incrementals_applied, archives_applied) = match build {
        Ok(v) => v,
        Err(e) => {
            drop(out_file);
            let _ = vfs.remove_file(&tmp);
            return Err(e);
        }
    };
    drop(out_file);

    // Verify rebuilt container before publishing it at `dest`.
    if opts.verify != VerifyLevel::None {
        let report = crate::doctor::verify::verify_file(vfs.clone(), &tmp, resolver, opts.verify)?;
        if !report.is_ok() {
            let first_msg = report
                .errors()
                .next()
                .map(|i| i.message.as_str())
                .unwrap_or("unknown verification error");
            let _ = vfs.remove_file(&tmp);
            return Err(error::corrupt(format!(
                "restored database failed verification: {first_msg}"
            )));
        }
    }

    // Re-check file identity isn't clobbered and atomically publish `dest`.
    let pub_res = if opts.overwrite {
        vfs.rename(&tmp, dest)
    } else {
        vfs.rename_noreplace(&tmp, dest)
    };
    if let Err(e) = pub_res {
        let _ = vfs.remove_file(&tmp);
        return Err(if e.kind() == std::io::ErrorKind::AlreadyExists {
            error::open_failed(dest, &e)
        } else {
            error::rename_failed(&tmp, dest, &e)
        });
    }
    if opts.sync == SyncMode::Full {
        let dir = parent_dir(dest);
        vfs.sync_dir(&dir).map_err(|e| error::fsync_failed(&dir, &e))?;
    }

    Ok(RestoreReport {
        path: dest.to_path_buf(),
        db_uuid: final_sb.db_uuid,
        commit_seq: final_sb.commit_seq.0,
        commit_lsn: final_sb.commit_seq.0.saturating_mul(LSN_STEP),
        page_count: final_sb.page_count,
        page_size: final_sb.page_size,
        page_generation: full_meta.page_generation,
        pages_applied,
        incrementals_applied,
        archives_applied,
        file_len,
        verified: opts.verify,
    })
}

fn apply_backup_file(
    vfs: &dyn Vfs,
    src_path: &Path,
    out_file: &dyn FileIo,
    out_path: &Path,
    expected_page_size: Option<u32>,
) -> Result<(Superblock, BackupManifestMeta, u64)> {
    let file = vfs
        .open(src_path, OpenMode::ReadOnly)
        .map_err(|e| error::open_failed(src_path, &e))?;
    let total_len = file.len().map_err(|e| error::read_failed(src_path, &e))?;
    let mut r = SeqReader { file: file.as_ref(), path: src_path, pos: 0, total_len };
    let mut hdr_buf = [0u8; STREAM_HEADER_LEN];
    r.read_exact(&mut hdr_buf)?;
    let hdr = decode_backup_header(&hdr_buf)?;
    if let Some(ps) = expected_page_size
        && hdr.page_size != ps
    {
        return Err(error::corrupt(format!(
            "backup \"{}\" page size {} does not match base page size {ps}",
            src_path.display(),
            hdr.page_size
        )));
    }
    let (meta, sb) = read_meta_and_sb::<BackupManifestMeta>(&mut r, src_path)?;
    let applied = consume_page_records(
        &mut r,
        hdr.page_size,
        hdr.base_page_count,
        hdr.target_page_count,
        sb.commit_seq,
        Some((out_file, out_path)),
    )?;
    // Verify superblock matches chosen slot rules on its own.
    let encoded = sb.encode()?;
    let decoded = Superblock::decode(&encoded)?;
    let _ = choose_slot(out_path, &[decoded, SlotStatus::Empty])?;
    Ok((sb, meta, applied))
}

fn apply_archive_file(
    vfs: &dyn Vfs,
    src_path: &Path,
    out_file: &dyn FileIo,
    out_path: &Path,
    expected_page_size: u32,
) -> Result<(Superblock, ArchiveSegmentMeta, u64)> {
    let file = vfs
        .open(src_path, OpenMode::ReadOnly)
        .map_err(|e| error::open_failed(src_path, &e))?;
    let total_len = file.len().map_err(|e| error::read_failed(src_path, &e))?;
    let mut r = SeqReader { file: file.as_ref(), path: src_path, pos: 0, total_len };
    let mut hdr_buf = [0u8; STREAM_HEADER_LEN];
    r.read_exact(&mut hdr_buf)?;
    let hdr = decode_archive_header(&hdr_buf)?;
    if hdr.page_size != expected_page_size {
        return Err(error::corrupt(format!(
            "archive \"{}\" page size {} does not match base page size {expected_page_size}",
            src_path.display(),
            hdr.page_size
        )));
    }
    let (meta, sb) = read_meta_and_sb::<ArchiveSegmentMeta>(&mut r, src_path)?;
    let applied = consume_page_records(
        &mut r,
        hdr.page_size,
        hdr.from_page_count,
        hdr.to_page_count,
        sb.commit_seq,
        Some((out_file, out_path)),
    )?;
    Ok((sb, meta, applied))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::container::options::{CompactOptions, CreateOptions, OpenOptions};
    use crate::io::MemVfs;
    use crate::roots::PrefixU64Roots;

    fn put_kv(c: &Container, k: &[u8], v: &[u8]) {
        let mut t = c.begin_write().unwrap();
        let dir = t.directory_root();
        let nd = t.put(dir, k, v).unwrap().root;
        t.set_directory_root(nd);
        t.commit().unwrap();
    }

    fn put_tree_kv(c: &Container, tree: &str, k: &[u8], v: &[u8]) {
        let mut t = c.begin_write().unwrap();
        let dir = t.directory_root();
        let dkey = format!("R{tree}").into_bytes();
        let root = match t.get(dir, &dkey).unwrap() {
            Some(bytes) => PageId(u64::from_le_bytes(bytes.as_slice().try_into().unwrap())),
            None => PageId::NONE,
        };
        let nr = t.put(root, k, v).unwrap().root;
        let nd = t.put(dir, &dkey, &nr.0.to_le_bytes()).unwrap().root;
        t.set_directory_root(nd);
        t.commit().unwrap();
    }

    fn read_tree_kv(snap: &Snapshot, tree: &str, k: &[u8]) -> Option<Vec<u8>> {
        let dkey = format!("R{tree}").into_bytes();
        let bytes = snap.directory().get(&dkey).unwrap()?;
        let root = PageId(u64::from_le_bytes(bytes.as_slice().try_into().unwrap()));
        snap.tree(root).unwrap().get(k).unwrap()
    }

    fn copts() -> CreateOptions {
        CreateOptions { sync: SyncMode::Off, ..CreateOptions::default() }
    }

    fn bopts() -> BackupOptions {
        BackupOptions { sync: SyncMode::Off, ..BackupOptions::default() }
    }

    fn ropts(target: Option<RecoveryTarget>) -> RestoreOptions {
        RestoreOptions {
            sync: SyncMode::Off,
            overwrite: true,
            verify: VerifyLevel::Full,
            target,
        }
    }

    #[test]
    fn full_backup_under_writes_restores_equal() {
        let vfs = Arc::new(MemVfs::new());
        let src = Path::new("/db/live.pga");
        let bak = Path::new("/bak/full.pgbak");
        let dst = Path::new("/restore/restored.pga");
        let resolver = PrefixU64Roots::new(b"R");

        let c = Container::create_with(vfs.clone(), src, &copts()).unwrap();
        record_writable_open(&c).unwrap();
        for i in 0..20u32 {
            put_tree_kv(&c, "main", &i.to_be_bytes(), format!("v{i}").as_bytes());
        }
        // Snapshot taken while more writes happen afterwards.
        let snap = c.snapshot();
        for i in 20..40u32 {
            put_tree_kv(&c, "main", &i.to_be_bytes(), format!("v{i}").as_bytes());
        }
        let rep = write_backup(vfs.clone(), &snap, bak, None, &bopts()).unwrap();
        assert_eq!(rep.kind, BackupKind::Full);
        assert_eq!(rep.commit_seq, snap.commit_seq().0);

        let rrep = restore_from_backups(vfs.clone(), dst, bak, &[], &[], &resolver, &ropts(None)).unwrap();
        assert_eq!(rrep.commit_seq, snap.commit_seq().0);

        let restored = Container::open_with(
            vfs.clone(),
            dst,
            &OpenOptions { read_only: true, sync: SyncMode::Off, verify: VerifyLevel::Full, ..OpenOptions::default() },
        )
        .unwrap();
        let rsnap = restored.snapshot();
        for i in 0..20u32 {
            assert_eq!(read_tree_kv(&rsnap, "main", &i.to_be_bytes()).as_deref(), Some(format!("v{i}").as_bytes()));
        }
        assert_eq!(read_tree_kv(&rsnap, "main", &25u32.to_be_bytes()), None);
    }

    #[test]
    fn incremental_after_reset_restores_revived_and_new_pages() {
        let vfs = Arc::new(MemVfs::new());
        let src = Path::new("/db/live.pga");
        let full = Path::new("/bak/full.pgbak");
        let inc = Path::new("/bak/inc1.pgbak");
        let dst = Path::new("/restore/out.pga");
        let resolver = PrefixU64Roots::new(b"R");

        let c = Container::create_with(vfs.clone(), src, &copts()).unwrap();
        record_writable_open(&c).unwrap();
        put_tree_kv(&c, "main", b"k1", b"old_root_value");
        let old_root_bytes = c.snapshot().directory().get(b"Rmain").unwrap().unwrap();
        // Move head forward before taking the full backup (old_root remains non-free in file).
        put_tree_kv(&c, "main", b"k1", b"before_reset_value");
        put_tree_kv(&c, "main", b"k2", b"second");
        let full_rep = write_backup(vfs.clone(), &c.snapshot(), full, None, &bopts()).unwrap();

        // Simulate branch reset back to `old_root`, then write new data.
        put_kv(&c, b"Rmain", &old_root_bytes);
        put_tree_kv(&c, "main", b"k3", b"after_reset_value");
        let expected_snap = c.snapshot();
        let inc_rep = write_backup(vfs.clone(), &expected_snap, inc, Some(full), &bopts()).unwrap();
        assert_eq!(inc_rep.kind, BackupKind::Incremental);
        assert!(inc_rep.base_page_count == full_rep.page_count);
        assert!(inc_rep.pages_written < full_rep.pages_written + inc_rep.page_count);

        restore_from_backups(
            vfs.clone(),
            dst,
            full,
            &[inc.to_path_buf()],
            &[],
            &resolver,
            &ropts(None),
        )
        .unwrap();

        let restored = Container::open_with(
            vfs,
            dst,
            &OpenOptions { read_only: true, sync: SyncMode::Off, verify: VerifyLevel::Full, ..OpenOptions::default() },
        )
        .unwrap();
        let rsnap = restored.snapshot();
        assert_eq!(read_tree_kv(&rsnap, "main", b"k1").as_deref(), Some(b"old_root_value".as_slice()));
        assert_eq!(read_tree_kv(&rsnap, "main", b"k2"), None);
        assert_eq!(read_tree_kv(&rsnap, "main", b"k3").as_deref(), Some(b"after_reset_value".as_slice()));
    }

    #[test]
    fn diverged_source_and_compaction_are_refused() {
        let vfs = Arc::new(MemVfs::new());
        let src = Path::new("/db/live.pga");
        let copy = Path::new("/db/restored_copy.pga");
        let full = Path::new("/bak/full.pgbak");
        let inc_bad = Path::new("/bak/inc_bad.pgbak");
        let inc_fb = Path::new("/bak/inc_fb.pgbak");
        let resolver = PrefixU64Roots::new(b"R");

        let c = Container::create_with(vfs.clone(), src, &copts()).unwrap();
        record_writable_open(&c).unwrap();
        put_tree_kv(&c, "main", b"a", b"1");
        // Snapshot the file bytes BEFORE the full backup commit (simulates restoring an older copy).
        let older_bytes = vfs.read_bytes(src).unwrap();
        put_tree_kv(&c, "main", b"b", b"2");
        put_tree_kv(&c, "main", b"c", b"3");
        write_backup(vfs.clone(), &c.snapshot(), full, None, &bopts()).unwrap();

        // Reopen the older copy as a new writer and write past the backup commit sequence.
        vfs.write_bytes(copy, older_bytes);
        let c_copy = Container::open_with(
            vfs.clone(),
            copy,
            &OpenOptions { sync: SyncMode::Off, ..OpenOptions::default() },
        )
        .unwrap();
        record_writable_open(&c_copy).unwrap();
        for i in 0..5 {
            put_tree_kv(&c_copy, "main", format!("x{i}").as_bytes(), b"div");
        }
        assert!(c_copy.commit_seq().0 > c.commit_seq().0);
        let err = write_backup(vfs.clone(), &c_copy.snapshot(), inc_bad, Some(full), &bopts()).unwrap_err();
        assert_eq!(err.sqlstate, SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE);

        // With fallback_full, it automatically takes a full backup instead.
        let fb = write_backup(
            vfs.clone(),
            &c_copy.snapshot(),
            inc_fb,
            Some(full),
            &BackupOptions { fallback_full: true, ..bopts() },
        )
        .unwrap();
        assert_eq!(fb.kind, BackupKind::Full);
        assert!(fb.fell_back_to_full);

        // Compaction bumps page_generation and refuses incremental against pre-compact backup.
        c.compact(&resolver, &CompactOptions::default()).unwrap();
        bump_page_generation(&c).unwrap();
        let err = write_backup(vfs, &c.snapshot(), inc_bad, Some(full), &bopts()).unwrap_err();
        assert_eq!(err.sqlstate, SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE);
        assert!(err.message.contains("page generation"));
    }

    #[test]
    fn pitr_archive_segments_restore_to_target_lsn_and_time() {
        let vfs = Arc::new(MemVfs::new());
        let src = Path::new("/db/live.pga");
        let full = Path::new("/bak/full.pgbak");
        let seg1 = Path::new("/arc/0001.pgarc");
        let seg2 = Path::new("/arc/0002.pgarc");
        let dst = Path::new("/restore/pitr.pga");
        let resolver = PrefixU64Roots::new(b"R");

        let c = Container::create_with(vfs.clone(), src, &copts()).unwrap();
        record_writable_open(&c).unwrap();
        put_tree_kv(&c, "main", b"k", b"v0");
        write_backup(
            vfs.clone(),
            &c.snapshot(),
            full,
            None,
            &BackupOptions { created_unix_ms: Some(1_000), ..bopts() },
        )
        .unwrap();

        put_tree_kv(&c, "main", b"k", b"v1");
        let s1 = write_archive_segment(
            vfs.clone(),
            &c.snapshot(),
            seg1,
            None,
            1,
            &BackupOptions { created_unix_ms: Some(2_000), ..bopts() },
        )
        .unwrap();

        put_tree_kv(&c, "main", b"k", b"v2");
        write_archive_segment(
            vfs.clone(),
            &c.snapshot(),
            seg2,
            Some(seg1),
            2,
            &BackupOptions { created_unix_ms: Some(3_000), ..bopts() },
        )
        .unwrap();

        // Restore by target LSN = seg1.
        restore_from_backups(
            vfs.clone(),
            dst,
            full,
            &[],
            &[seg2.to_path_buf(), seg1.to_path_buf()],
            &resolver,
            &ropts(Some(RecoveryTarget::Lsn(s1.commit_lsn))),
        )
        .unwrap();
        let r1 = Container::open_with(
            vfs.clone(),
            dst,
            &OpenOptions { read_only: true, sync: SyncMode::Off, ..OpenOptions::default() },
        )
        .unwrap();
        assert_eq!(read_tree_kv(&r1.snapshot(), "main", b"k").as_deref(), Some(b"v1".as_slice()));

        // Restore by target timestamp = 2500 -> stops at seg1 (2000 <= 2500 < 3000).
        restore_from_backups(
            vfs.clone(),
            dst,
            full,
            &[],
            &[seg1.to_path_buf(), seg2.to_path_buf()],
            &resolver,
            &ropts(Some(RecoveryTarget::TimestampUnixMs(2_500))),
        )
        .unwrap();
        let r2 = Container::open_with(
            vfs,
            dst,
            &OpenOptions { read_only: true, sync: SyncMode::Off, ..OpenOptions::default() },
        )
        .unwrap();
        assert_eq!(read_tree_kv(&r2.snapshot(), "main", b"k").as_deref(), Some(b"v1".as_slice()));
    }

    #[test]
    fn refuses_known_pg_archive_tools() {
        for cmd in [
            "pgbackrest --stanza=main archive-push %p",
            "/usr/local/bin/wal-g wal-push %p",
            "env FOO=1 wal-e wal-push %p",
            "barman-wal-archive backup srv %p",
            "pg_basebackup -D /tmp/b",
            "pg_receivewal -D /tmp/w",
            "pg_rewind --target-pgdata=/data",
        ] {
            let err = check_archive_command(cmd).unwrap_err();
            assert_eq!(err.sqlstate.code(), "0A000", "expected 0A000 for {cmd}");
        }
        assert!(check_archive_command("cp %p /backups/%f").is_ok());
        assert!(check_archive_command("pgarbor archive --dir /backups").is_ok());
    }

    #[test]
    fn parse_lsn_and_timestamps() {
        assert_eq!(parse_lsn("0/1A2B3C").unwrap(), 0x1A2B3C);
        assert_eq!(parse_lsn("1/0").unwrap(), 1u64 << 32);
        assert_eq!(format_lsn(0x1_0000_0008), "1/8");
        assert_eq!(parse_timestamp_unix_ms("1970-01-01T00:00:01Z").unwrap(), 1_000);
        assert_eq!(parse_timestamp_unix_ms("1970-01-01 01:00:01+01:00").unwrap(), 1_000);
        assert_eq!(parse_timestamp_unix_ms("2026-12-23T10:14:05.250+00:00").unwrap(), 1_798_020_845_250);
        // Bare timestamp without offset is refused.
        assert!(parse_timestamp_unix_ms("2026-12-23T10:14:05").is_err());
    }

    #[test]
    fn backup_start_stop_tracks_active_flag() {
        let vfs = Arc::new(MemVfs::new());
        let c = Container::create_with(vfs, Path::new("/b.pga"), &copts()).unwrap();
        let entry = start_backup("test-backup-flag", &c.snapshot());
        assert!(is_backup_active());
        let stopped = stop_backup("test-backup-flag").unwrap();
        assert_eq!(stopped.label, entry.label);
    }

    #[test]
    fn encrypted_backup_and_restore_fail_closed_with_0a000() {
        use crate::io::{EncryptedVfs, EncryptionKey};

        let mem = Arc::new(MemVfs::new());
        let enc_vfs: Arc<dyn Vfs> = Arc::new(EncryptedVfs::new(
            mem.clone(),
            EncryptionKey::from_raw([0x33u8; 32]),
        ));
        let src = Path::new("/enc_bak/live.pga");
        let bak = Path::new("/enc_bak/full.pgbak");
        let dst = Path::new("/enc_bak/out.pga");
        let c = Container::create_with(enc_vfs.clone(), src, &copts()).unwrap();
        put_tree_kv(&c, "main", b"k", b"secret");
        let err = write_backup(enc_vfs.clone(), &c.snapshot(), bak, None, &bopts()).unwrap_err();
        assert_eq!(err.sqlstate.code(), "0A000");
        // Even with an unencrypted archive VFS, an encrypted source snapshot must fail closed.
        let err2 = write_backup(mem.clone(), &c.snapshot(), bak, None, &bopts()).unwrap_err();
        assert_eq!(err2.sqlstate.code(), "0A000");
        let err3 = write_archive_segment(
            mem,
            &c.snapshot(),
            Path::new("/enc_bak/0001.pgarc"),
            None,
            1,
            &bopts(),
        )
        .unwrap_err();
        assert_eq!(err3.sqlstate.code(), "0A000");
        let err4 = restore_from_backups(
            enc_vfs,
            dst,
            bak,
            &[],
            &[],
            &PrefixU64Roots::new(b"R"),
            &ropts(None),
        )
        .unwrap_err();
        assert_eq!(err4.sqlstate.code(), "0A000");
    }

    #[test]
    fn backup_refuses_snapshot_with_unflushed_deferred_commits() {
        let vfs = Arc::new(MemVfs::new());
        let src = Path::new("/def_bak/live.pga");
        let bak = Path::new("/def_bak/full.pgbak");
        let c = Container::create_with(
            vfs.clone(),
            src,
            &CreateOptions { sync: SyncMode::Full, ..CreateOptions::default() },
        )
        .unwrap();
        {
            let mut w = c.begin_write().unwrap();
            let nr = w.put(w.directory_root(), b"k", b"deferred").unwrap().root;
            w.set_directory_root(nr);
            w.commit_deferred().unwrap();
        }
        let err = write_backup(vfs.clone(), &c.snapshot(), bak, None, &bopts()).unwrap_err();
        assert_eq!(err.sqlstate, SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE);
        c.flush_durable().unwrap();
        let rep = write_backup(vfs, &c.snapshot(), bak, None, &bopts()).unwrap();
        assert_eq!(rep.commit_seq, c.commit_seq().0);
    }
}
