// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
//! Append-only, tamper-evident SHA-256 hash-chained JSONL audit log.
use std::fmt::Write as _;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use pgarbor_common::{PgError, Result, SqlState};

/// Maximum permitted length in bytes of one serialized JSONL audit record.
pub const MAX_LINE_BYTES: usize = 1024 * 1024;

struct FileLock<'a>(&'a File);

impl<'a> FileLock<'a> {
    fn exclusive(file: &'a File) -> Result<Self> {
        file.lock()
            .map(|()| Self(file))
            .map_err(|err| PgError::new(SqlState::IO_ERROR, format!("cannot lock audit log: {err}")))
    }

    fn shared(file: &'a File) -> Result<Self> {
        file.lock_shared()
            .map(|()| Self(file))
            .map_err(|err| PgError::new(SqlState::IO_ERROR, format!("cannot lock audit log: {err}")))
    }
}

impl Drop for FileLock<'_> {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// Genesis `prev_hash` for the first record (`seq = 1`) in a fresh audit chain.
pub const GENESIS_PREV_HASH: &str =
    "0000000000000000000000000000000000000000000000000000000000000000";

/// Payload fields supplied when appending an audit event.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AuditEvent {
    pub event: String,
    pub user: String,
    pub database: String,
    pub branch: String,
    pub client: String,
    pub detail: String,
}

/// Complete persisted JSONL audit record with sequence number, timestamp, and hash link.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuditRecord {
    pub seq: u64,
    pub ts_unix_ms: u64,
    pub event: String,
    pub user: String,
    pub database: String,
    pub branch: String,
    pub client: String,
    pub detail: String,
    pub prev_hash: String,
    pub hash: String,
}

/// Outcome of verifying an audit log file with [`verify_chain`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifyReport {
    pub records: u64,
    pub valid: bool,
    pub first_seq: Option<u64>,
    pub last_seq: Option<u64>,
    pub head_hash: String,
    pub error: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TailDigest {
    offset: u64,
    len: usize,
    sha256: [u8; 32],
}

impl TailDigest {
    fn compute(offset: u64, bytes: &[u8]) -> Self {
        Self { offset, len: bytes.len(), sha256: pgarbor_common::crypto::sha256(bytes) }
    }
}

#[cfg(unix)]
fn file_dev_ino(meta: &std::fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (meta.dev(), meta.ino())
}

#[cfg(unix)]
fn file_stamp(meta: &std::fs::Metadata) -> (i64, i64, i64, i64) {
    use std::os::unix::fs::MetadataExt;
    (meta.ctime(), meta.ctime_nsec(), meta.mtime(), meta.mtime_nsec())
}

#[cfg(not(unix))]
fn file_stamp(meta: &std::fs::Metadata) -> (i64, i64, i64, i64) {
    let d = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).unwrap_or_default();
    (0, 0, i64::try_from(d.as_secs()).unwrap_or(i64::MAX), i64::from(d.subsec_nanos()))
}

fn corrupted(msg: impl Into<String>) -> PgError {
    PgError::new(SqlState::DATA_CORRUPTED, msg)
}

fn open_regular_file(path: &Path, create_append: bool) -> Result<(File, std::fs::Metadata)> {
    #[cfg(not(unix))]
    if std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(PgError::new(SqlState::IO_ERROR, "audit log path must be a regular file"));
    }
    let mut opts = OpenOptions::new();
    opts.read(true);
    if create_append {
        opts.create(true).append(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        if create_append {
            opts.mode(0o600);
        }
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = opts.open(path).map_err(|err| {
        let verb = if create_append { "open" } else { "read" };
        PgError::new(SqlState::IO_ERROR, format!("cannot {verb} audit log: {err}"))
    })?;
    let meta = file
        .metadata()
        .map_err(|err| PgError::new(SqlState::IO_ERROR, format!("cannot inspect audit log: {err}")))?;
    if !meta.is_file() {
        return Err(PgError::new(SqlState::IO_ERROR, "audit log path must be a regular file"));
    }
    Ok((file, meta))
}

fn tail_matches(mut file: &File, tail: Option<TailDigest>) -> Result<bool> {
    let Some(t) = tail else { return Ok(true); };
    file.seek(SeekFrom::Start(t.offset))
        .map_err(|err| PgError::new(SqlState::IO_ERROR, format!("cannot seek audit log: {err}")))?;
    let mut buf = vec![0u8; t.len];
    if file.read_exact(&mut buf).is_err() {
        return Ok(false);
    }
    Ok(pgarbor_common::crypto::ct_eq(&pgarbor_common::crypto::sha256(&buf), &t.sha256))
}

struct AuditLogInner {
    file: File,
    next_seq: u64,
    prev_hash: String,
    last_len: u64,
    #[cfg(unix)]
    dev_ino: (u64, u64),
    last_stamp: (i64, i64, i64, i64),
    last_tail: Option<TailDigest>,
}

/// Thread-safe append-only audit log writer (created with mode `0600` on Unix).
pub struct AuditLog {
    path: PathBuf,
    inner: Mutex<AuditLogInner>,
}

impl std::fmt::Debug for AuditLog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuditLog").field("path", &self.path).finish_non_exhaustive()
    }
}

impl AuditLog {
    /// Open or create an audit log file, enforcing mode `0600` on Unix and resuming from the tail
    /// hash after verifying any existing chain.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let (file, meta) = open_regular_file(&path, true)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if meta.permissions().mode() & 0o777 != 0o600 {
                file.set_permissions(std::fs::Permissions::from_mode(0o600))
                    .map_err(|err| PgError::new(SqlState::IO_ERROR, format!("cannot chmod audit log to 0600: {err}")))?;
            }
        }
        let (report, last_tail, last_len, last_stamp) = {
            let _lock = FileLock::exclusive(&file)?;
            let meta = file
                .metadata()
                .map_err(|err| PgError::new(SqlState::IO_ERROR, format!("cannot inspect audit log: {err}")))?;
            let (report, tail) = verify_chain_from(&file, 0, 1, GENESIS_PREV_HASH.to_owned())?;
            (report, tail, meta.len(), file_stamp(&meta))
        };
        if !report.valid {
            return Err(PgError::new(
                SqlState::DATA_CORRUPTED,
                format!(
                    "audit log integrity check failed: {}",
                    report.error.as_deref().unwrap_or("corrupted chain")
                ),
            ));
        }
        let next_seq = report.last_seq.unwrap_or(0).checked_add(1).ok_or_else(|| {
            PgError::new(SqlState::INTERNAL_ERROR, "audit log sequence overflow")
        })?;
        Ok(Self {
            path,
            inner: Mutex::new(AuditLogInner {
                file,
                next_seq,
                prev_hash: report.head_hash,
                last_len,
                #[cfg(unix)]
                dev_ino: file_dev_ino(&meta),
                last_stamp,
                last_tail,
            }),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Append a new hash-chained record, flush it, and advance the in-memory chain tip.
    pub fn append(&self, event: AuditEvent) -> Result<AuditRecord> {
        let ts_unix_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
            .unwrap_or(0);
        self.append_at(ts_unix_ms, event)
    }

    /// Append a record with an explicit Unix timestamp in milliseconds.
    ///
    /// # Partial-write (`ENOSPC`) fail-closed recovery
    /// On a write/flush/`sync_data` failure (for example `ENOSPC`), this method returns
    /// `SqlState::IO_ERROR` (`58030`) without advancing the in-memory chain tip (`next_seq`,
    /// `prev_hash`, `last_len`, `last_stamp`, `last_tail`):
    /// - If 0 bytes reached disk (`file.len() == last_len`), the chain remains valid and later
    ///   appends resume cleanly from the unchanged tip once space is available.
    /// - If a partial record was written (`file.len() > last_len` without a complete canonical
    ///   newline-terminated JSON line), both subsequent `append_at` calls and `AuditLog::open` /
    ///   `verify_chain` on restart run `verify_chain_from` and fail closed with
    ///   `SqlState::DATA_CORRUPTED` (`XX001`) instead of overwriting or skipping the partial tail.
    ///   Recovery requires operator intervention (free space and restore/rotate/remediate the file).
    pub fn append_at(&self, ts_unix_ms: u64, event: AuditEvent) -> Result<AuditRecord> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let AuditLogInner {
            file, next_seq: cur_next_seq, prev_hash: cur_prev_hash, last_len,
            #[cfg(unix)] dev_ino, last_stamp, last_tail,
        } = &mut *inner;
        let (seq, prev_hash, hash) = {
            let _lock = FileLock::exclusive(file)?;
            let meta = file
                .metadata()
                .map_err(|err| PgError::new(SqlState::IO_ERROR, format!("cannot inspect audit log: {err}")))?;
            #[cfg(unix)]
            {
                let path_meta = std::fs::symlink_metadata(&self.path).map_err(|_| {
                    PgError::new(SqlState::IO_ERROR, "audit log file was rotated or replaced")
                })?;
                if !path_meta.is_file()
                    || file_dev_ino(&path_meta) != *dev_ino
                    || file_dev_ino(&meta) != *dev_ino
                {
                    return Err(PgError::new(SqlState::IO_ERROR, "audit log file was rotated or replaced"));
                }
            }
            let current_len = meta.len();
            let current_stamp = file_stamp(&meta);
            if current_len < *last_len {
                return Err(corrupted("audit log integrity check failed: file truncated or replaced"));
            } else if current_len > *last_len {
                if !tail_matches(file, *last_tail)? {
                    return Err(corrupted("audit log integrity check failed: tail record modified"));
                }
                let (report, tail) = verify_chain_from(file, *last_len, *cur_next_seq, cur_prev_hash.clone())?;
                if !report.valid {
                    return Err(corrupted(format!("audit log integrity check failed: {}", report.error.as_deref().unwrap_or("corrupted chain"))));
                }
                let Some(last_seq) = report.last_seq.filter(|_| report.records > 0) else {
                    return Err(corrupted("audit log integrity check failed: file grew without valid records"));
                };
                *cur_next_seq = last_seq.checked_add(1).ok_or_else(|| PgError::new(SqlState::INTERNAL_ERROR, "audit log sequence overflow"))?;
                *cur_prev_hash = report.head_hash;
                *last_len = current_len;
                *last_tail = tail;
                *last_stamp = current_stamp;
            } else if !tail_matches(file, *last_tail)? {
                return Err(corrupted("audit log integrity check failed: tail record modified"));
            } else if current_stamp != *last_stamp {
                let (report, tail) = verify_chain_from(file, 0, 1, GENESIS_PREV_HASH.to_owned())?;
                if !report.valid || report.head_hash != *cur_prev_hash || report.last_seq.unwrap_or(0).checked_add(1) != Some(*cur_next_seq) || tail != *last_tail {
                    return Err(corrupted(format!("audit log integrity check failed: {}", report.error.as_deref().unwrap_or("chain rewritten"))));
                }
                *last_stamp = current_stamp;
            }
            let seq = *cur_next_seq;
            let next_seq = seq.checked_add(1).ok_or_else(|| PgError::new(SqlState::INTERNAL_ERROR, "audit log sequence overflow"))?;
            let prev_hash = cur_prev_hash.clone();
            let without_hash = canonical_without_hash(seq, ts_unix_ms, &event, &prev_hash);
            let hash = compute_hash(&prev_hash, &without_hash);
            let mut line = String::with_capacity(without_hash.len() + hash.len() + 12);
            line.push_str(&without_hash[..without_hash.len() - 1]);
            let _ = writeln!(line, ",\"hash\":\"{hash}\"}}");
            if line.len() - 1 > MAX_LINE_BYTES {
                return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("audit log record exceeds {MAX_LINE_BYTES} byte limit")));
            }
            let mut out = &*file;
            // On ENOSPC or any partial write, returning early leaves the in-memory tip untouched;
            // any partial bytes written past `last_len` cause subsequent appends and reopen
            // verification to fail closed with DATA_CORRUPTED until an operator remediates the log.
            out.write_all(line.as_bytes())
                .and_then(|()| out.flush())
                .and_then(|()| out.sync_data())
                .map_err(|err| PgError::new(SqlState::IO_ERROR, format!("cannot append audit log: {err}")))?;
            *cur_next_seq = next_seq;
            *cur_prev_hash = hash.clone();
            *last_len = current_len.saturating_add(line.len() as u64);
            *last_tail = Some(TailDigest::compute(current_len, line.as_bytes()));
            if let Ok(after_meta) = file.metadata() {
                *last_stamp = file_stamp(&after_meta);
            }
            (seq, prev_hash, hash)
        };
        Ok(AuditRecord {
            seq,
            ts_unix_ms,
            event: event.event,
            user: event.user,
            database: event.database,
            branch: event.branch,
            client: event.client,
            detail: event.detail,
            prev_hash,
            hash,
        })
    }
}

/// Verify the SHA-256 hash chain, sequence continuity, canonical JSON formatting, and completeness
/// of an audit log file by streaming line-by-line with a bounded per-line buffer.
pub fn verify_chain(path: impl AsRef<Path>) -> Result<VerifyReport> {
    let (file, _meta) = open_regular_file(path.as_ref(), false)?;
    let _lock = FileLock::shared(&file)?;
    verify_chain_from(&file, 0, 1, GENESIS_PREV_HASH.to_owned()).map(|(r, _)| r)
}

#[path = "audit_log_parse.rs"]
mod audit_log_parse;
use audit_log_parse::{canonical_without_hash, compute_hash, verify_chain_from};

#[cfg(test)]
#[path = "audit_log_tests.rs"]
mod tests;
