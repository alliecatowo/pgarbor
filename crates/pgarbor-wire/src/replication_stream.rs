//! PGArbor-to-PGArbor distributed streaming replication (`docs/design/next-generation.md` section 6,
//! units R2 and R5; `contracts/amendments/wire-standby-replication.md`).
//!
//! ## Wire protocol
//! Dedicated TCP stream (distinct from the PostgreSQL v3 listener so `replication=true` on the
//! SQL port continues to fail closed with `0A000`). Both peers start with the 8-byte greeting
//! `b"PGAREP\x01\0"`. Every subsequent frame is:
//! `tag(u8) | len(u32 BE) | checksum([u8; 8]) | payload([u8; len])`,
//! where `checksum` is the first 8 bytes of `SHA-256(tag || len_be || payload)` and `len` is
//! bounded against [`MAX_REPL_FRAME_LEN`] before allocating.
//!
//! ## Directory metadata (forward-compatible `M*` keys)
//! - `Mwriter_id`: 16-byte random writer id assigned on primary start / promotion.
//! - `Mwriter_epoch`: u64 LE monotonically bumped by `promote` (stale primaries fail loudly).
//! - `Mpage_generation`: u64 LE bumped whenever page IDs are renumbered by compaction.
//! - `Mwriter_history`: bounded list of `(writer_id, max_commit_seq)` proving lineage.
//! - `Mstandby_mode`: 1-byte marker (`1` = standby, `0`/absent = writable primary).
//! - `Mpromoted_from`: audit record of the writer replaced by `promote`.
//! - `Mrepl_h:<commit_seq BE>`: replicated history entries under page checksums.
//!
//! ## Synchronous standby acknowledgment without holding the writer mutex
//! [`SyncAckHub`] uses its own `Mutex` + `Condvar`, never the container's writer mutex. Writers
//! release the primary writer lock upon local commit, call [`SyncAckHub::notify_primary_commit`],
//! and wait in [`SyncAckHub::wait_for_sync_ack`] while concurrent writers continue committing.
#![allow(clippy::too_many_arguments)]

#[cfg(not(target_arch = "wasm32"))]
use std::collections::{BTreeMap, HashMap, HashSet};
#[cfg(not(target_arch = "wasm32"))]
use std::fs::{File, OpenOptions as FsOpenOptions};
#[cfg(not(target_arch = "wasm32"))]
use std::io::{self, Read, Write};
#[cfg(not(target_arch = "wasm32"))]
use std::net::{SocketAddr, TcpListener, TcpStream};
#[cfg(not(target_arch = "wasm32"))]
use std::ops::Bound;
#[cfg(not(target_arch = "wasm32"))]
use std::path::{Path, PathBuf};
#[cfg(not(target_arch = "wasm32"))]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(not(target_arch = "wasm32"))]
use std::sync::{Arc, Condvar, Mutex, RwLock};
#[cfg(not(target_arch = "wasm32"))]
use std::thread::JoinHandle;
#[cfg(not(target_arch = "wasm32"))]
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[cfg(not(target_arch = "wasm32"))]
use pgarbor::{Database, OpenOptions, VerifyLevel};
#[cfg(not(target_arch = "wasm32"))]
use pgarbor_common::{KvRead, KvWrite, PageId};
use pgarbor_common::{PgError, Result, SqlState};
#[cfg(not(target_arch = "wasm32"))]
use sha2::{Digest, Sha256};

#[cfg(not(target_arch = "wasm32"))]
use crate::config::ServerConfig;
#[cfg(not(target_arch = "wasm32"))]
use crate::shared::Shared;

/// 8-byte connection greeting identifying the PGArbor streaming replication protocol v1.
pub const REPL_MAGIC: [u8; 8] = *b"PGAREP\x01\0";
/// Protocol version embedded in greeting and Hello/Welcome payloads.
pub const REPL_PROTOCOL_VERSION: u32 = 1;
/// Upper bound on any single replication frame payload (64 MiB), checked before allocation.
pub const MAX_REPL_FRAME_LEN: usize = 64 * 1024 * 1024;
/// Maximum number of lineage entries retained in `Mwriter_history`.
pub const MAX_WRITER_HISTORY: usize = 256;
/// Default grace period before standby reclaim punches unmarked pages (10 minutes).
pub const DEFAULT_RECLAIM_GRACE_SECS: u64 = 600;

/// Directory metadata keys (forward-compatible `M*` namespace).
pub const META_WRITER_ID: &[u8] = b"Mwriter_id";
pub const META_WRITER_EPOCH: &[u8] = b"Mwriter_epoch";
pub const META_PAGE_GENERATION: &[u8] = b"Mpage_generation";
pub const META_WRITER_HISTORY: &[u8] = b"Mwriter_history";
pub const META_STANDBY_MODE: &[u8] = b"Mstandby_mode";
pub const META_PROMOTED_FROM: &[u8] = b"Mpromoted_from";
pub const META_HISTORY_PREFIX: &[u8] = b"Mrepl_h:";

const SUPERBLOCK_MAGIC: [u8; 8] = *b"PGARBOR\0";
const SUPERBLOCK_FORMAT_VERSION: u32 = 1;
const SUPERBLOCK_SLOT_SIZE: usize = 4096;
const SUPERBLOCK_ENCODED_LEN: usize = 92;
const PAGES_OFFSET: u64 = 8192;
const PAGE_MAGIC: u32 = u32::from_le_bytes(*b"PGAp");
const PAGE_HEADER_LEN: usize = 32;
const MAX_TREE_DEPTH: u32 = 64;

const PAGE_KIND_LEAF: u8 = 1;
const PAGE_KIND_INTERNAL: u8 = 2;
const PAGE_KIND_OVERFLOW: u8 = 3;

const LEAF_HEADER_LEN: usize = 4;
const INTERNAL_HEADER_LEN: usize = 12;
const SLOT_LEN: usize = 2;
const LEAF_CELL_OVERHEAD: usize = 7;
const INTERNAL_CELL_OVERHEAD: usize = 10;
const OVERFLOW_REF_LEN: usize = 8;
const OVERFLOW_HEADER_LEN: usize = 8;
const VTAG_INLINE: u8 = 0;
const VTAG_OVERFLOW: u8 = 1;

const TAG_HELLO: u8 = 0x01;
const TAG_ACK: u8 = 0x02;
const TAG_PING: u8 = 0x03;
const TAG_BYE: u8 = 0x04;
const TAG_WELCOME: u8 = 0x10;
const TAG_PAGE_DATA: u8 = 0x11;
const TAG_COMMIT_BATCH: u8 = 0x12;
const TAG_ERROR: u8 = 0x1F;

const MODE_FULL: u8 = 0;
const MODE_INCREMENTAL: u8 = 1;

const STANDBY_LOCK_SUFFIX: &str = ".standby.lock";
const STANDBY_STATE_SUFFIX: &str = ".standby-state";
const STANDBY_HISTORY_SUFFIX: &str = ".standby-history";
const REPL_TEMP_SUFFIX: &str = ".repl-tmp";
const STATE_MAGIC: [u8; 8] = *b"PGASTB\x01\0";
const HISTORY_FILE_MAGIC: [u8; 8] = *b"PGAHST\x01\0";

/// Lineage entry recording the highest commit sequence known to belong to `writer_id`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WriterHistoryEntry {
    pub writer_id: [u8; 16],
    pub max_commit_seq: u64,
}

/// Replication identity stored in a container's directory tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplicationIdentity {
    pub db_uuid: [u8; 16],
    pub writer_id: [u8; 16],
    pub writer_epoch: u64,
    pub page_generation: u64,
    pub commit_seq: u64,
    pub page_count: u64,
    pub standby_mode: bool,
    pub writer_history: Vec<WriterHistoryEntry>,
}

/// Commit-level history entry replicated alongside page batches.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryEntry {
    pub branch_id: [u8; 16],
    pub commit_seq: u64,
    pub unix_us: i64,
    pub data_root: u64,
    pub directory_root: u64,
    pub extra_databases: Vec<(u32, u64)>,
}

/// Synchronous replication wait policy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SyncReplMode {
    /// Return immediately after local durable fsync.
    Async,
    /// Wait (without holding the primary's writer mutex) until `min_standbys` connected
    /// standbys report a durable flush at or past `commit_seq`.
    Sync { min_standbys: usize, timeout: std::time::Duration },
}

impl Default for SyncReplMode {
    fn default() -> Self {
        SyncReplMode::Async
    }
}

/// Outcome of waiting for synchronous standby flush acknowledgment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SyncAckResult {
    pub commit_seq: u64,
    pub acked_standbys: usize,
    pub waited: std::time::Duration,
}

/// Configuration for the primary's replication streaming endpoint.
#[derive(Clone, Debug)]
pub struct ReplicationServerConfig {
    pub host: String,
    pub port: u16,
    pub sync_mode: SyncReplMode,
    pub poll_interval: std::time::Duration,
    pub io_timeout: std::time::Duration,
    pub max_standbys: usize,
    /// Optional delay hook on the sender path (none in production).
    pub allow_full_copy_fallback: bool,
}

impl Default for ReplicationServerConfig {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".to_string(),
            port: 0,
            sync_mode: SyncReplMode::Async,
            poll_interval: std::time::Duration::from_millis(25),
            io_timeout: std::time::Duration::from_secs(30),
            max_standbys: 32,
            allow_full_copy_fallback: false,
        }
    }
}

/// Configuration for a standby follower (`pgarbor standby --primary <url> --data <file>`).
#[derive(Clone)]
pub struct StandbyConfig {
    pub primary_url: String,
    pub data_path: std::path::PathBuf,
    pub read_host: String,
    pub read_port: u16,
    pub auth: crate::config::AuthPolicy,
    pub max_connections: usize,
    pub allow_nonloopback: bool,
    pub reclaim_interval: std::time::Duration,
    pub reclaim_grace: std::time::Duration,
    pub reclaim_report_only: bool,
    pub reconnect_interval: std::time::Duration,
    pub io_timeout: std::time::Duration,
    /// Strictly `false` by default so diverged sources fail loudly.
    pub allow_full_copy: bool,
    /// Optional fixed standby id (generated randomly and persisted otherwise).
    pub standby_id: Option<[u8; 16]>,
    /// Optional hook called immediately before sending each durable flush `Ack`.
    /// Intended for deterministic synchronous-ack tests.
    #[cfg(not(target_arch = "wasm32"))]
    pub before_ack: Option<Arc<dyn Fn(u64) + Send + Sync>>,
}

impl std::fmt::Debug for StandbyConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StandbyConfig")
            .field("primary_url", &self.primary_url)
            .field("data_path", &self.data_path)
            .field("read_host", &self.read_host)
            .field("read_port", &self.read_port)
            .field("auth", &self.auth)
            .field("max_connections", &self.max_connections)
            .field("allow_nonloopback", &self.allow_nonloopback)
            .field("reclaim_interval", &self.reclaim_interval)
            .field("reclaim_grace", &self.reclaim_grace)
            .field("reclaim_report_only", &self.reclaim_report_only)
            .field("reconnect_interval", &self.reconnect_interval)
            .field("io_timeout", &self.io_timeout)
            .field("allow_full_copy", &self.allow_full_copy)
            .field("standby_id", &self.standby_id)
            .finish()
    }
}

impl StandbyConfig {
    pub fn new(primary_url: impl Into<String>, data_path: impl Into<std::path::PathBuf>) -> Self {
        Self {
            primary_url: primary_url.into(),
            data_path: data_path.into(),
            read_host: "127.0.0.1".to_string(),
            read_port: 0,
            auth: crate::config::AuthPolicy::Auto,
            max_connections: 100,
            allow_nonloopback: false,
            reclaim_interval: std::time::Duration::from_secs(60),
            reclaim_grace: std::time::Duration::from_secs(DEFAULT_RECLAIM_GRACE_SECS),
            reclaim_report_only: false,
            reconnect_interval: std::time::Duration::from_millis(250),
            io_timeout: std::time::Duration::from_secs(30),
            allow_full_copy: false,
            standby_id: None,
            #[cfg(not(target_arch = "wasm32"))]
            before_ack: None,
        }
    }
}

/// Snapshot of standby replication progress.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StandbyStatus {
    pub standby_id: [u8; 16],
    pub db_uuid: [u8; 16],
    pub writer_id: [u8; 16],
    pub writer_epoch: u64,
    pub page_generation: u64,
    pub applied_commit_seq: u64,
    pub applied_page_count: u64,
    pub history_entries: usize,
    pub connected: bool,
    pub batches_applied: u64,
}

/// Report from one independent standby reclaim pass.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReclaimReport {
    pub total_pages: u64,
    pub reachable_pages: u64,
    pub unmarked_pages: u64,
    pub candidates_waiting: u64,
    pub punched_pages: u64,
    pub punched_bytes: u64,
    pub punch_supported: bool,
    pub report_only: bool,
}

/// Outcome of promoting a standby to a writable primary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PromoteReport {
    pub old_writer_id: [u8; 16],
    pub new_writer_id: [u8; 16],
    pub old_writer_epoch: u64,
    pub new_writer_epoch: u64,
    pub page_generation: u64,
    pub commit_seq: u64,
    pub history_entries_imported: usize,
}

/// Parse a primary replication URL (`pgarbor-repl://host:port`, `postgres://host:port`, or `host:port`).
pub fn parse_primary_url(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "primary URL must not be empty"));
    }
    let without_scheme = if let Some(rest) = trimmed.strip_prefix("pgarbor-repl://") {
        rest
    } else if let Some(rest) = trimmed.strip_prefix("postgres://") {
        rest
    } else if let Some(rest) = trimmed.strip_prefix("postgresql://") {
        rest
    } else if trimmed.contains("://") {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("unsupported replication URL scheme in \"{trimmed}\""),
        ));
    } else {
        trimmed
    };
    let authority = without_scheme
        .split(['/', '?'])
        .next()
        .unwrap_or("");
    let host_port = authority
        .rsplit('@')
        .next()
        .unwrap_or("");
    if host_port.is_empty() {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("missing host:port in primary URL \"{trimmed}\""),
        ));
    }
    let (host, port_str) = if let Some(rest) = host_port.strip_prefix('[') {
        let Some((h, after)) = rest.split_once("]:") else {
            return Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("missing port in primary URL \"{trimmed}\""),
            ));
        };
        (format!("[{h}]"), after)
    } else {
        let Some((h, p)) = host_port.rsplit_once(':') else {
            return Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("missing port in primary URL \"{trimmed}\""),
            ));
        };
        (h.to_string(), p)
    };
    if host.is_empty() || host == "[]" {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("missing host in primary URL \"{trimmed}\""),
        ));
    }
    let port: u16 = port_str.parse().map_err(|_| {
        PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("invalid port \"{port_str}\" in primary URL \"{trimmed}\""),
        )
    })?;
    if port == 0 {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("port must be nonzero in primary URL \"{trimmed}\""),
        ));
    }
    Ok(format!("{host}:{port}"))
}

/// Format a 16-byte id as lowercase hex.
pub fn hex16(id: &[u8; 16]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(32);
    for &b in id {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

#[cfg(target_arch = "wasm32")]
fn wasm_unimplemented<T>() -> Result<T> {
    Err(PgError::unimplemented(
        "REPL-WASM",
        "PGArbor streaming replication requires TCP sockets and OS files",
    ))
}

#[cfg(target_arch = "wasm32")]
#[derive(Debug, Default)]
pub struct SyncAckHub;

#[cfg(target_arch = "wasm32")]
pub struct ReplicationServer;

#[cfg(target_arch = "wasm32")]
impl ReplicationServer {
    pub fn start(_db: pgarbor::Database, _cfg: ReplicationServerConfig) -> Result<Self> {
        wasm_unimplemented()
    }
    pub fn local_addr(&self) -> std::net::SocketAddr {
        std::net::SocketAddr::from(([127, 0, 0, 1], 0))
    }
    pub fn url(&self) -> String {
        String::new()
    }
    pub fn hub(&self) -> std::sync::Arc<SyncAckHub> {
        std::sync::Arc::new(SyncAckHub)
    }
    pub fn notify_commit(&self, _commit_seq: u64) {}
    pub fn wait_for_sync_ack(&self, _commit_seq: u64) -> Result<SyncAckResult> {
        wasm_unimplemented()
    }
    pub fn shutdown(&self) -> Result<()> {
        Ok(())
    }
}

#[cfg(target_arch = "wasm32")]
pub struct StandbyNode;

#[cfg(target_arch = "wasm32")]
impl StandbyNode {
    pub fn start(_cfg: StandbyConfig) -> Result<Self> {
        wasm_unimplemented()
    }
}

#[cfg(target_arch = "wasm32")]
pub fn promote_file(_path: &std::path::Path, _verify: pgarbor::VerifyLevel) -> Result<PromoteReport> {
    wasm_unimplemented()
}

// ===============================================================================================
// Non-wasm32 implementation
// ===============================================================================================

#[cfg(not(target_arch = "wasm32"))]
mod imp {
    use super::*;

    // ---- Pure-Rust CRC32C (Castagnoli) matching `crc32c` crate for superblock/page checks ----

    const CRC32C_TABLE: [u32; 256] = {
        let mut table = [0u32; 256];
        let mut i = 0usize;
        while i < 256 {
            let mut crc = i as u32;
            let mut j = 0;
            while j < 8 {
                if crc & 1 != 0 {
                    crc = (crc >> 1) ^ 0x82F6_3B78;
                } else {
                    crc >>= 1;
                }
                j += 1;
            }
            table[i] = crc;
            i += 1;
        }
        table
    };

    pub(crate) fn crc32c_append(mut crc: u32, data: &[u8]) -> u32 {
        crc = !crc;
        for &b in data {
            let idx = ((crc ^ u32::from(b)) & 0xff) as usize;
            crc = (crc >> 8) ^ CRC32C_TABLE[idx];
        }
        !crc
    }

    pub(crate) fn crc32c(data: &[u8]) -> u32 {
        crc32c_append(0, data)
    }

    // ---- Safe cursor helpers ----

    fn read_u8(buf: &[u8], pos: &mut usize) -> Result<u8> {
        let b = *buf.get(*pos).ok_or_else(|| protocol_err("truncated replication payload"))?;
        *pos += 1;
        Ok(b)
    }

    fn read_bytes<'a>(buf: &'a [u8], pos: &mut usize, len: usize) -> Result<&'a [u8]> {
        let end = pos.checked_add(len).ok_or_else(|| protocol_err("replication payload length overflow"))?;
        let slice = buf.get(*pos..end).ok_or_else(|| protocol_err("truncated replication payload"))?;
        *pos = end;
        Ok(slice)
    }

    fn read_arr<const N: usize>(buf: &[u8], pos: &mut usize) -> Result<[u8; N]> {
        let s = read_bytes(buf, pos, N)?;
        <[u8; N]>::try_from(s).map_err(|_| protocol_err("truncated replication payload"))
    }

    fn read_u16_le(buf: &[u8], pos: &mut usize) -> Result<u16> {
        Ok(u16::from_le_bytes(read_arr(buf, pos)?))
    }

    fn read_u32_le(buf: &[u8], pos: &mut usize) -> Result<u32> {
        Ok(u32::from_le_bytes(read_arr(buf, pos)?))
    }

    fn read_u32_be(buf: &[u8], pos: &mut usize) -> Result<u32> {
        Ok(u32::from_be_bytes(read_arr(buf, pos)?))
    }

    fn read_u64_le(buf: &[u8], pos: &mut usize) -> Result<u64> {
        Ok(u64::from_le_bytes(read_arr(buf, pos)?))
    }

    fn read_u64_be(buf: &[u8], pos: &mut usize) -> Result<u64> {
        Ok(u64::from_be_bytes(read_arr(buf, pos)?))
    }

    fn read_i64_be(buf: &[u8], pos: &mut usize) -> Result<i64> {
        Ok(i64::from_be_bytes(read_arr(buf, pos)?))
    }

    fn protocol_err(msg: impl Into<String>) -> PgError {
        PgError::new(SqlState::PROTOCOL_VIOLATION, msg)
    }

    fn diverged_err(msg: impl Into<String>) -> PgError {
        PgError::new(SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE, msg)
    }

    fn now_unix_us() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| i64::try_from(d.as_micros()).unwrap_or(i64::MAX))
            .unwrap_or(0)
    }

    fn random_id16() -> [u8; 16] {
        let mut id = [0u8; 16];
        loop {
            rand::fill(&mut id);
            if id != [0u8; 16] {
                return id;
            }
        }
    }

    fn sibling_path(path: &Path, suffix: &str) -> PathBuf {
        let mut os = path.as_os_str().to_os_string();
        os.push(suffix);
        PathBuf::from(os)
    }

    fn parent_dir(path: &Path) -> PathBuf {
        match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
            _ => PathBuf::from("."),
        }
    }

    fn sync_dir(dir: &Path) -> io::Result<()> {
        #[cfg(unix)]
        {
            File::open(dir)?.sync_all()
        }
        #[cfg(not(unix))]
        {
            let _ = dir;
            Ok(())
        }
    }

    fn file_len_for(page_size: u32, page_count: u64) -> Result<u64> {
        page_count
            .checked_mul(u64::from(page_size))
            .and_then(|n| PAGES_OFFSET.checked_add(n))
            .ok_or_else(|| PgError::corruption("page count overflows file offset"))
    }

    fn page_offset(page_size: u32, page_id: u64) -> Result<u64> {
        if page_id == 0 {
            return Err(PgError::corruption("null page id 0 cannot be addressed"));
        }
        (page_id - 1)
            .checked_mul(u64::from(page_size))
            .and_then(|n| PAGES_OFFSET.checked_add(n))
            .ok_or_else(|| PgError::corruption("page id overflows file offset"))
    }

    fn read_exact_at(file: &File, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let mut done = 0usize;
        while done < buf.len() {
            #[cfg(unix)]
            let res = std::os::unix::fs::FileExt::read_at(file, &mut buf[done..], offset + done as u64);
            #[cfg(windows)]
            let res = std::os::windows::fs::FileExt::seek_read(file, &mut buf[done..], offset + done as u64);
            match res {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        format!("short read at offset {offset}"),
                    ));
                }
                Ok(n) => done += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    fn read_fill_at(file: &File, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let mut done = 0usize;
        while done < buf.len() {
            #[cfg(unix)]
            let res = std::os::unix::fs::FileExt::read_at(file, &mut buf[done..], offset + done as u64);
            #[cfg(windows)]
            let res = std::os::windows::fs::FileExt::seek_read(file, &mut buf[done..], offset + done as u64);
            match res {
                Ok(0) => break,
                Ok(n) => done += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(done)
    }

    fn write_all_at(file: &File, offset: u64, buf: &[u8]) -> io::Result<()> {
        let mut done = 0usize;
        while done < buf.len() {
            #[cfg(unix)]
            let res = std::os::unix::fs::FileExt::write_at(file, &buf[done..], offset + done as u64);
            #[cfg(windows)]
            let res = std::os::windows::fs::FileExt::seek_write(file, &buf[done..], offset + done as u64);
            match res {
                Ok(0) => return Err(io::Error::from_raw_os_error(28)),
                Ok(n) => done += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    // ---- Superblock & page raw header validation ----

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) struct RawSuperblock {
        pub(crate) page_size: u32,
        pub(crate) db_uuid: [u8; 16],
        pub(crate) commit_seq: u64,
        pub(crate) directory_root: u64,
        pub(crate) page_count: u64,
    }

    fn decode_raw_superblock(bytes: &[u8]) -> Result<Option<RawSuperblock>> {
        let b = bytes.get(..SUPERBLOCK_ENCODED_LEN).ok_or_else(|| protocol_err("superblock image too short"))?;
        if b.iter().all(|&x| x == 0) {
            return Ok(None);
        }
        let mut pos = 0;
        let magic = read_arr::<8>(b, &mut pos)?;
        if magic != SUPERBLOCK_MAGIC {
            return Err(PgError::corruption("invalid superblock magic in replication stream"));
        }
        let stored_crc = u32::from_le_bytes(
            <[u8; 4]>::try_from(b.get(88..92).ok_or_else(|| protocol_err("truncated superblock crc"))?)
                .map_err(|_| protocol_err("truncated superblock crc"))?,
        );
        let computed_crc = crc32c(&b[0..88]);
        if stored_crc != computed_crc {
            return Err(PgError::corruption(format!(
                "superblock checksum mismatch in replication stream (computed 0x{computed_crc:08x}, stored 0x{stored_crc:08x})"
            )));
        }
        let version = read_u32_le(b, &mut pos)?;
        if version != SUPERBLOCK_FORMAT_VERSION {
            return Err(PgError::corruption(format!("unsupported superblock format version {version}")));
        }
        let reserved0 = read_u32_le(b, &mut pos)?;
        let _feature_flags = read_u64_le(b, &mut pos)?;
        let page_size = read_u32_le(b, &mut pos)?;
        let reserved1 = read_u32_le(b, &mut pos)?;
        let db_uuid = read_arr::<16>(b, &mut pos)?;
        let commit_seq = read_u64_le(b, &mut pos)?;
        let directory_root = read_u64_le(b, &mut pos)?;
        let page_count = read_u64_le(b, &mut pos)?;
        let freelist_root = read_u64_le(b, &mut pos)?;
        if reserved0 != 0 || reserved1 != 0 || freelist_root != 0 {
            return Err(PgError::corruption("invalid reserved or freelist field in superblock"));
        }
        if !page_size.is_power_of_two() || !(4096..=65536).contains(&page_size) {
            return Err(PgError::corruption(format!("invalid page size {page_size} in superblock")));
        }
        if commit_seq == 0 || directory_root > page_count {
            return Err(PgError::corruption("invalid commit_seq or directory_root in superblock"));
        }
        Ok(Some(RawSuperblock { page_size, db_uuid, commit_seq, directory_root, page_count }))
    }

    fn verify_raw_page(page_size: u32, expected_id: u64, raw: &[u8]) -> Result<(u8, &[u8])> {
        if raw.len() != page_size as usize {
            return Err(protocol_err(format!(
                "page {expected_id} length {} does not match page size {page_size}",
                raw.len()
            )));
        }
        if expected_id == 0 {
            return Err(protocol_err("page id 0 is invalid"));
        }
        if raw.iter().all(|&x| x == 0) {
            return Err(PgError::corruption(format!("page {expected_id} in replication stream is all zeroes")));
        }
        let mut pos = 0;
        let magic = read_u32_le(raw, &mut pos)?;
        if magic != PAGE_MAGIC {
            return Err(PgError::corruption(format!("page {expected_id} has bad magic 0x{magic:08x}")));
        }
        let kind = read_u8(raw, &mut pos)?;
        let flags = read_u8(raw, &mut pos)?;
        let reserved = read_u16_le(raw, &mut pos)?;
        let header_id = read_u64_le(raw, &mut pos)?;
        let _commit_seq = read_u64_le(raw, &mut pos)?;
        let stored_crc = read_u32_le(raw, &mut pos)?;
        let payload_len = read_u32_le(raw, &mut pos)? as usize;
        let cap = (page_size as usize).saturating_sub(PAGE_HEADER_LEN);
        if payload_len > cap {
            return Err(PgError::corruption(format!(
                "page {expected_id} payload length {payload_len} exceeds capacity {cap}"
            )));
        }
        let mut hdr = [0u8; PAGE_HEADER_LEN];
        hdr.copy_from_slice(&raw[..PAGE_HEADER_LEN]);
        hdr[24..28].copy_from_slice(&[0, 0, 0, 0]);
        let payload = &raw[PAGE_HEADER_LEN..PAGE_HEADER_LEN + payload_len];
        let computed_crc = crc32c_append(crc32c(&hdr), payload);
        if computed_crc != stored_crc {
            return Err(PgError::corruption(format!(
                "page {expected_id} checksum mismatch (computed 0x{computed_crc:08x}, stored 0x{stored_crc:08x})"
            )));
        }
        if !matches!(kind, 1..=4) || flags != 0 || reserved != 0 {
            return Err(PgError::corruption(format!("page {expected_id} has unsupported kind/flags")));
        }
        if header_id != expected_id {
            return Err(PgError::corruption(format!(
                "page {expected_id} header claims page {header_id}"
            )));
        }
        Ok((kind, payload))
    }

    // ---- B+tree and BranchRecord reachability tracer (used by primary stream & standby reclaim) ----

    fn parse_branch_record_roots(value: &[u8], out: &mut Vec<u64>) -> Result<()> {
        if value.is_empty() {
            return Err(PgError::corruption("empty branch record"));
        }
        let mut pos = 0;
        let ver = read_u8(value, &mut pos)?;
        if ver != 1 && ver != 2 {
            return Err(PgError::corruption(format!("unsupported branch record version {ver}")));
        }
        let _id = read_arr::<16>(value, &mut pos)?;
        let state = read_u8(value, &mut pos)?;
        let flags = read_u8(value, &mut pos)?;
        let _parent = read_arr::<16>(value, &mut pos)?;
        let data_root = read_u64_le(value, &mut pos)?;
        let _created_at_seq = read_u64_le(value, &mut pos)?;
        let _head_seq = read_u64_le(value, &mut pos)?;
        let _created_ms = read_u64_le(value, &mut pos)?;
        let _updated_ms = read_u64_le(value, &mut pos)?;
        let _generation = read_u64_le(value, &mut pos)?;
        let _deleted_seq = read_u64_le(value, &mut pos)?;
        let _deleted_ms = read_u64_le(value, &mut pos)?;
        let name_len = usize::from(read_u16_le(value, &mut pos)?);
        let _name = read_bytes(value, &mut pos, name_len)?;
        let snap_count = read_u32_le(value, &mut pos)? as usize;
        let mut snap_roots = Vec::with_capacity(snap_count.min(2048));
        for _ in 0..snap_count {
            let label_len = usize::from(read_u16_le(value, &mut pos)?);
            let _label = read_bytes(value, &mut pos, label_len)?;
            let root = read_u64_le(value, &mut pos)?;
            let _cseq = read_u64_le(value, &mut pos)?;
            let _cms = read_u64_le(value, &mut pos)?;
            let _kind = read_u8(value, &mut pos)?;
            snap_roots.push(root);
        }
        let db_count = read_u32_le(value, &mut pos)? as usize;
        let mut extra_roots = Vec::with_capacity(db_count.min(1024));
        for _ in 0..db_count {
            let _oid = read_u32_le(value, &mut pos)?;
            let root = read_u64_le(value, &mut pos)?;
            extra_roots.push(root);
        }
        let mut fork_roots = Vec::new();
        if ver == 2 {
            // 1 fork point for the branch itself, then 1 per snapshot.
            for _ in 0..(1 + snap_count) {
                let tag = read_u8(value, &mut pos)?;
                match tag {
                    0 => {}
                    1 => {
                        let _src = read_arr::<16>(value, &mut pos)?;
                        let _seq = read_u64_le(value, &mut pos)?;
                        let _ms = read_u64_le(value, &mut pos)?;
                        let froot = read_u64_le(value, &mut pos)?;
                        fork_roots.push(froot);
                        let fdb_count = read_u32_le(value, &mut pos)? as usize;
                        for _ in 0..fdb_count {
                            let _oid = read_u32_le(value, &mut pos)?;
                            let r = read_u64_le(value, &mut pos)?;
                            fork_roots.push(r);
                        }
                    }
                    2 => {
                        let _src = read_arr::<16>(value, &mut pos)?;
                        let _seq = read_u64_le(value, &mut pos)?;
                        let _ms = read_u64_le(value, &mut pos)?;
                        let _released_ms = read_u64_le(value, &mut pos)?;
                    }
                    other => {
                        return Err(PgError::corruption(format!("unknown fork tag {other} in branch record")));
                    }
                }
            }
        }
        if pos != value.len() {
            return Err(PgError::corruption("trailing bytes in branch record"));
        }
        let holds_roots = state == 0 || (state == 1 && (flags & 0x02) != 0);
        if holds_roots {
            if data_root != 0 {
                out.push(data_root);
            }
            for r in extra_roots {
                if r != 0 {
                    out.push(r);
                }
            }
            for r in snap_roots {
                if r != 0 {
                    out.push(r);
                }
            }
            for r in fork_roots {
                if r != 0 {
                    out.push(r);
                }
            }
        }
        Ok(())
    }

    fn leaf_cells<'a>(payload: &'a [u8]) -> Result<Vec<(&'a [u8], u8, u32, &'a [u8])>> {
        let mut pos = 0;
        let nkeys = usize::from(read_u16_le(payload, &mut pos)?);
        let _level = read_u16_le(payload, &mut pos)?;
        let slots_end = LEAF_HEADER_LEN
            .checked_add(nkeys.checked_mul(SLOT_LEN).ok_or_else(|| PgError::corruption("leaf slot overflow"))?)
            .ok_or_else(|| PgError::corruption("leaf slot overflow"))?;
        if slots_end > payload.len() {
            return Err(PgError::corruption("leaf slot array exceeds payload"));
        }
        let mut out = Vec::with_capacity(nkeys);
        for i in 0..nkeys {
            let slot_off = LEAF_HEADER_LEN + i * SLOT_LEN;
            let cell_off = usize::from(u16::from_le_bytes([payload[slot_off], payload[slot_off + 1]]));
            let mut cpos = cell_off;
            let klen = usize::from(read_u16_le(payload, &mut cpos)?);
            let vtag = read_u8(payload, &mut cpos)?;
            let vlen = read_u32_le(payload, &mut cpos)?;
            let key = read_bytes(payload, &mut cpos, klen)?;
            let stored = match vtag {
                VTAG_INLINE => vlen as usize,
                VTAG_OVERFLOW => OVERFLOW_REF_LEN,
                other => return Err(PgError::corruption(format!("unknown leaf value tag {other}"))),
            };
            let vbytes = read_bytes(payload, &mut cpos, stored)?;
            let _ = LEAF_CELL_OVERHEAD;
            out.push((key, vtag, vlen, vbytes));
        }
        Ok(out)
    }

    fn internal_children(payload: &[u8]) -> Result<Vec<u64>> {
        let mut pos = 0;
        let nkeys = usize::from(read_u16_le(payload, &mut pos)?);
        let _level = read_u16_le(payload, &mut pos)?;
        let first_child = read_u64_le(payload, &mut pos)?;
        let slots_end = INTERNAL_HEADER_LEN
            .checked_add(nkeys.checked_mul(SLOT_LEN).ok_or_else(|| PgError::corruption("internal slot overflow"))?)
            .ok_or_else(|| PgError::corruption("internal slot overflow"))?;
        if slots_end > payload.len() {
            return Err(PgError::corruption("internal slot array exceeds payload"));
        }
        let mut children = Vec::with_capacity(nkeys + 1);
        children.push(first_child);
        for i in 0..nkeys {
            let slot_off = INTERNAL_HEADER_LEN + i * SLOT_LEN;
            let cell_off = usize::from(u16::from_le_bytes([payload[slot_off], payload[slot_off + 1]]));
            let mut cpos = cell_off;
            let klen = usize::from(read_u16_le(payload, &mut cpos)?);
            let child = read_u64_le(payload, &mut cpos)?;
            let _key = read_bytes(payload, &mut cpos, klen)?;
            let _ = INTERNAL_CELL_OVERHEAD;
            children.push(child);
        }
        Ok(children)
    }

    fn trace_overflow_chain(
        page_size: u32,
        page_count: u64,
        read_raw: &dyn Fn(u64) -> Result<Vec<u8>>,
        first: u64,
        total_len: u32,
        reachable: &mut HashSet<u64>,
    ) -> Result<Vec<u8>> {
        let chunk_cap = (page_size as usize).saturating_sub(PAGE_HEADER_LEN + OVERFLOW_HEADER_LEN);
        if chunk_cap == 0 {
            return Err(PgError::corruption("invalid overflow chunk capacity"));
        }
        let max_pages = (u64::from(total_len)).div_ceil(chunk_cap as u64).max(1);
        let mut cur = first;
        let mut out = Vec::with_capacity(total_len as usize);
        for _ in 0..max_pages {
            if cur == 0 || cur > page_count {
                return Err(PgError::corruption(format!("overflow page {cur} out of range (page_count {page_count})")));
            }
            let raw = read_raw(cur)?;
            let (kind, payload) = verify_raw_page(page_size, cur, &raw)?;
            if kind != PAGE_KIND_OVERFLOW {
                return Err(PgError::corruption(format!("expected overflow page at {cur}, found kind {kind}")));
            }
            if payload.len() < OVERFLOW_HEADER_LEN {
                return Err(PgError::corruption(format!("overflow page {cur} truncated")));
            }
            reachable.insert(cur);
            let mut p = 0;
            let next = read_u64_le(payload, &mut p)?;
            out.extend_from_slice(&payload[OVERFLOW_HEADER_LEN..]);
            cur = next;
            if cur == 0 {
                break;
            }
        }
        if cur != 0 {
            return Err(PgError::corruption("overflow chain longer than value length"));
        }
        if out.len() != total_len as usize {
            return Err(PgError::corruption(format!(
                "overflow chain length mismatch: got {}, expected {total_len}",
                out.len()
            )));
        }
        Ok(out)
    }

    fn mark_overflow_chain(
        page_size: u32,
        page_count: u64,
        read_raw: &dyn Fn(u64) -> Result<Vec<u8>>,
        first: u64,
        total_len: u32,
        reachable: &mut HashSet<u64>,
    ) -> Result<()> {
        let chunk_cap = (page_size as usize).saturating_sub(PAGE_HEADER_LEN + OVERFLOW_HEADER_LEN);
        if chunk_cap == 0 {
            return Err(PgError::corruption("invalid overflow chunk capacity"));
        }
        let max_pages = (u64::from(total_len)).div_ceil(chunk_cap as u64).max(1);
        let mut cur = first;
        for _ in 0..max_pages {
            if cur == 0 || cur > page_count {
                return Err(PgError::corruption(format!("overflow page {cur} out of range (page_count {page_count})")));
            }
            if !reachable.insert(cur) {
                return Ok(());
            }
            let raw = read_raw(cur)?;
            let (kind, payload) = verify_raw_page(page_size, cur, &raw)?;
            if kind != PAGE_KIND_OVERFLOW {
                return Err(PgError::corruption(format!("expected overflow page at {cur}, found kind {kind}")));
            }
            if payload.len() < OVERFLOW_HEADER_LEN {
                return Err(PgError::corruption(format!("overflow page {cur} truncated")));
            }
            let mut p = 0;
            cur = read_u64_le(payload, &mut p)?;
            if cur == 0 {
                return Ok(());
            }
        }
        Err(PgError::corruption("overflow chain longer than value length"))
    }

    fn mark_tree_pages(
        page_size: u32,
        page_count: u64,
        read_raw: &dyn Fn(u64) -> Result<Vec<u8>>,
        root: u64,
        reachable: &mut HashSet<u64>,
        collect_dir_branch_roots: bool,
        branch_roots: &mut Vec<u64>,
    ) -> Result<()> {
        if root == 0 {
            return Ok(());
        }
        let mut stack = vec![(root, 0u32)];
        while let Some((id, depth)) = stack.pop() {
            if depth > MAX_TREE_DEPTH {
                return Err(PgError::corruption("b-tree too deep, possible cycle"));
            }
            if id == 0 || id > page_count {
                return Err(PgError::corruption(format!("page {id} out of range (page_count {page_count})")));
            }
            if !reachable.insert(id) {
                continue;
            }
            let raw = read_raw(id)?;
            let (kind, payload) = verify_raw_page(page_size, id, &raw)?;
            match kind {
                PAGE_KIND_LEAF => {
                    for (key, vtag, vlen, vbytes) in leaf_cells(payload)? {
                        match vtag {
                            VTAG_OVERFLOW => {
                                let first = u64::from_le_bytes(
                                    <[u8; 8]>::try_from(vbytes)
                                        .map_err(|_| PgError::corruption("bad overflow reference"))?,
                                );
                                if collect_dir_branch_roots && key.first() == Some(&b'B') {
                                    let val = trace_overflow_chain(page_size, page_count, read_raw, first, vlen, reachable)?;
                                    parse_branch_record_roots(&val, branch_roots)?;
                                } else {
                                    mark_overflow_chain(page_size, page_count, read_raw, first, vlen, reachable)?;
                                }
                            }
                            VTAG_INLINE => {
                                if collect_dir_branch_roots && key.first() == Some(&b'B') {
                                    parse_branch_record_roots(vbytes, branch_roots)?;
                                }
                            }
                            _ => {}
                        }
                    }
                }
                PAGE_KIND_INTERNAL => {
                    for child in internal_children(payload)? {
                        stack.push((child, depth + 1));
                    }
                }
                other => {
                    return Err(PgError::corruption(format!("expected b-tree node at {id}, found kind {other}")));
                }
            }
        }
        Ok(())
    }

    pub(crate) fn trace_reachable_from_roots(
        page_size: u32,
        page_count: u64,
        dir_roots: &[u64],
        read_raw: &dyn Fn(u64) -> Result<Vec<u8>>,
    ) -> Result<HashSet<u64>> {
        let mut reachable = HashSet::new();
        let mut branch_roots = Vec::new();
        for &dir_root in dir_roots {
            if dir_root != 0 {
                mark_tree_pages(
                    page_size,
                    page_count,
                    read_raw,
                    dir_root,
                    &mut reachable,
                    true,
                    &mut branch_roots,
                )?;
            }
        }
        for broot in branch_roots {
            if broot != 0 {
                mark_tree_pages(
                    page_size,
                    page_count,
                    read_raw,
                    broot,
                    &mut reachable,
                    false,
                    &mut Vec::new(),
                )?;
            }
        }
        Ok(reachable)
    }

    // ---- Metadata encoding/decoding ----

    fn encode_writer_history(entries: &[WriterHistoryEntry]) -> Vec<u8> {
        let slice = if entries.len() > MAX_WRITER_HISTORY {
            &entries[entries.len() - MAX_WRITER_HISTORY..]
        } else {
            entries
        };
        let mut out = Vec::with_capacity(4 + slice.len() * 24);
        out.extend_from_slice(&(slice.len() as u32).to_le_bytes());
        for e in slice {
            out.extend_from_slice(&e.writer_id);
            out.extend_from_slice(&e.max_commit_seq.to_le_bytes());
        }
        out
    }

    fn decode_writer_history(bytes: &[u8]) -> Result<Vec<WriterHistoryEntry>> {
        let mut pos = 0;
        let count = read_u32_le(bytes, &mut pos)? as usize;
        if count > MAX_WRITER_HISTORY * 4 {
            return Err(PgError::corruption("writer history exceeds limit"));
        }
        let mut out = Vec::with_capacity(count);
        for _ in 0..count {
            let writer_id = read_arr::<16>(bytes, &mut pos)?;
            let max_commit_seq = read_u64_le(bytes, &mut pos)?;
            out.push(WriterHistoryEntry { writer_id, max_commit_seq });
        }
        if pos != bytes.len() {
            return Err(PgError::corruption("trailing bytes in writer history"));
        }
        Ok(out)
    }

    fn encode_history_entry(e: &HistoryEntry) -> Vec<u8> {
        let mut out = Vec::with_capacity(1 + 16 + 8 + 8 + 8 + 8 + 4 + e.extra_databases.len() * 12);
        out.push(1);
        out.extend_from_slice(&e.branch_id);
        out.extend_from_slice(&e.commit_seq.to_le_bytes());
        out.extend_from_slice(&e.unix_us.to_be_bytes());
        out.extend_from_slice(&e.data_root.to_le_bytes());
        out.extend_from_slice(&e.directory_root.to_le_bytes());
        out.extend_from_slice(&(e.extra_databases.len() as u32).to_le_bytes());
        for &(oid, root) in &e.extra_databases {
            out.extend_from_slice(&oid.to_le_bytes());
            out.extend_from_slice(&root.to_le_bytes());
        }
        out
    }

    fn decode_history_entry(bytes: &[u8]) -> Result<HistoryEntry> {
        let mut pos = 0;
        let ver = read_u8(bytes, &mut pos)?;
        if ver != 1 {
            return Err(PgError::corruption(format!("unsupported replication history entry version {ver}")));
        }
        let branch_id = read_arr::<16>(bytes, &mut pos)?;
        let commit_seq = read_u64_le(bytes, &mut pos)?;
        let unix_us = read_i64_be(bytes, &mut pos)?;
        let data_root = read_u64_le(bytes, &mut pos)?;
        let directory_root = read_u64_le(bytes, &mut pos)?;
        let extra_len = read_u32_le(bytes, &mut pos)? as usize;
        if extra_len > 65_536 {
            return Err(PgError::corruption("too many extra databases in history entry"));
        }
        let mut extra_databases = Vec::with_capacity(extra_len);
        for _ in 0..extra_len {
            let oid = read_u32_le(bytes, &mut pos)?;
            let root = read_u64_le(bytes, &mut pos)?;
            extra_databases.push((oid, root));
        }
        if pos != bytes.len() {
            return Err(PgError::corruption("trailing bytes in history entry"));
        }
        Ok(HistoryEntry { branch_id, commit_seq, unix_us, data_root, directory_root, extra_databases })
    }

    fn history_key(commit_seq: u64) -> Vec<u8> {
        let mut k = Vec::with_capacity(META_HISTORY_PREFIX.len() + 8);
        k.extend_from_slice(META_HISTORY_PREFIX);
        k.extend_from_slice(&commit_seq.to_be_bytes());
        k
    }

    fn read_identity_from_kv(
        dir: &dyn KvRead,
        db_uuid: [u8; 16],
        commit_seq: u64,
        page_count: u64,
    ) -> Result<ReplicationIdentity> {
        let writer_id = match dir.get(META_WRITER_ID)? {
            Some(v) => <[u8; 16]>::try_from(v.as_slice())
                .map_err(|_| PgError::corruption("malformed Mwriter_id"))?,
            None => [0u8; 16],
        };
        let writer_epoch = match dir.get(META_WRITER_EPOCH)? {
            Some(v) => u64::from_le_bytes(
                <[u8; 8]>::try_from(v.as_slice())
                    .map_err(|_| PgError::corruption("malformed Mwriter_epoch"))?,
            ),
            None => 0,
        };
        let page_generation = match dir.get(META_PAGE_GENERATION)? {
            Some(v) => u64::from_le_bytes(
                <[u8; 8]>::try_from(v.as_slice())
                    .map_err(|_| PgError::corruption("malformed Mpage_generation"))?,
            ),
            None => 0,
        };
        let standby_mode = match dir.get(META_STANDBY_MODE)? {
            Some(v) => v.first().copied().unwrap_or(0) != 0,
            None => false,
        };
        let writer_history = match dir.get(META_WRITER_HISTORY)? {
            Some(v) => decode_writer_history(&v)?,
            None => Vec::new(),
        };
        Ok(ReplicationIdentity {
            db_uuid,
            writer_id,
            writer_epoch,
            page_generation,
            commit_seq,
            page_count,
            standby_mode,
            writer_history,
        })
    }

    /// Read the current replication identity from an open database.
    pub fn read_identity(db: &Database) -> Result<ReplicationIdentity> {
        let snap = db.engine().container().snapshot();
        let sb = snap.superblock();
        read_identity_from_kv(&snap.directory(), sb.db_uuid.0, sb.commit_seq.0, sb.page_count)
    }

    /// Record a fresh random `writer_id` on a writable primary open while preserving prior
    /// lineage inside `Mwriter_history` so cleanly disconnected standbys can resume incrementally.
    /// Refuses read-only databases (`25006`) and databases still in standby mode (`55000`).
    pub fn init_primary_identity(db: &Database) -> Result<ReplicationIdentity> {
        let container = db.engine().container();
        if container.is_read_only() {
            return Err(PgError::new(
                SqlState::READ_ONLY_SQL_TRANSACTION,
                "cannot initialize replication identity on a read-only database",
            ));
        }
        let mut w = container.begin_write()?;
        let base_sb = *w.base_superblock();
        let dir_root = w.directory_root();
        let next_seq = w.commit_seq().0;
        let mut t = w.tree(dir_root);
        let current = read_identity_from_kv(&t, base_sb.db_uuid.0, base_sb.commit_seq.0, base_sb.page_count)?;
        if current.standby_mode {
            return Err(diverged_err(
                "database is in standby mode; run `pgarbor promote` before starting a primary replication stream",
            ));
        }
        let mut new_writer_id = random_id16();
        while new_writer_id == current.writer_id {
            new_writer_id = random_id16();
        }
        let mut history = current.writer_history;
        if current.writer_id != [0u8; 16] {
            if let Some(entry) = history.iter_mut().find(|e| e.writer_id == current.writer_id) {
                entry.max_commit_seq = entry.max_commit_seq.max(base_sb.commit_seq.0);
            } else {
                history.push(WriterHistoryEntry {
                    writer_id: current.writer_id,
                    max_commit_seq: base_sb.commit_seq.0,
                });
            }
        }
        history.push(WriterHistoryEntry { writer_id: new_writer_id, max_commit_seq: next_seq });
        if history.len() > MAX_WRITER_HISTORY {
            let drop_n = history.len() - MAX_WRITER_HISTORY;
            history.drain(0..drop_n);
        }
        t.put(META_WRITER_ID, &new_writer_id)?;
        t.put(META_WRITER_EPOCH, &current.writer_epoch.to_le_bytes())?;
        t.put(META_PAGE_GENERATION, &current.page_generation.to_le_bytes())?;
        t.put(META_WRITER_HISTORY, &encode_writer_history(&history))?;
        t.put(META_STANDBY_MODE, &[0])?;
        let new_dir = t.root();
        drop(t);
        w.set_directory_root(new_dir);
        let committed_seq = w.commit()?;
        let after_sb = container.superblock();
        Ok(ReplicationIdentity {
            db_uuid: after_sb.db_uuid.0,
            writer_id: new_writer_id,
            writer_epoch: current.writer_epoch,
            page_generation: current.page_generation,
            commit_seq: committed_seq.0,
            page_count: after_sb.page_count,
            standby_mode: false,
            writer_history: history,
        })
    }

    /// Bump `Mpage_generation` (call after `compact()` renumbers page IDs).
    pub fn bump_page_generation(db: &Database) -> Result<u64> {
        let container = db.engine().container();
        if container.is_read_only() {
            return Err(PgError::new(
                SqlState::READ_ONLY_SQL_TRANSACTION,
                "cannot bump page generation on a read-only database",
            ));
        }
        let mut w = container.begin_write()?;
        let dir_root = w.directory_root();
        let mut t = w.tree(dir_root);
        let cur = match t.get(META_PAGE_GENERATION)? {
            Some(v) => u64::from_le_bytes(
                <[u8; 8]>::try_from(v.as_slice())
                    .map_err(|_| PgError::corruption("malformed Mpage_generation"))?,
            ),
            None => 0,
        };
        let next = cur
            .checked_add(1)
            .ok_or_else(|| PgError::internal("page generation counter overflow"))?;
        t.put(META_PAGE_GENERATION, &next.to_le_bytes())?;
        let new_dir = t.root();
        drop(t);
        w.set_directory_root(new_dir);
        w.commit()?;
        Ok(next)
    }

    /// Record a commit-level history entry in the directory tree under `Mrepl_h:<seq BE>`.
    pub fn record_history_entry(db: &Database, entry: &HistoryEntry) -> Result<()> {
        let container = db.engine().container();
        if container.is_read_only() {
            return Err(PgError::new(
                SqlState::READ_ONLY_SQL_TRANSACTION,
                "cannot record replication history on a read-only database",
            ));
        }
        let mut w = container.begin_write()?;
        let dir_root = w.directory_root();
        let mut t = w.tree(dir_root);
        t.put(&history_key(entry.commit_seq), &encode_history_entry(entry))?;
        let new_dir = t.root();
        drop(t);
        w.set_directory_root(new_dir);
        w.commit()?;
        Ok(())
    }

    fn read_history_entries_after(dir: &dyn KvRead, after_seq: u64, up_to_seq: u64) -> Result<Vec<HistoryEntry>> {
        let start = history_key(after_seq.saturating_add(1));
        let mut out = Vec::new();
        for item in dir.scan(Bound::Included(start.as_slice()), Bound::Unbounded)? {
            let (key, val) = item?;
            if !key.starts_with(META_HISTORY_PREFIX) {
                break;
            }
            let entry = decode_history_entry(&val)?;
            if entry.commit_seq > up_to_seq {
                break;
            }
            out.push(entry);
        }
        Ok(out)
    }

    fn synthesize_history_entry(dir: &dyn KvRead, commit_seq: u64, directory_root: u64) -> HistoryEntry {
        let default_id = dir
            .get(b"Mdefault_branch")
            .ok()
            .flatten()
            .and_then(|v| <[u8; 16]>::try_from(v.as_slice()).ok())
            .unwrap_or([0u8; 16]);
        let mut data_root = 0u64;
        if default_id != [0u8; 16] {
            let mut bkey = Vec::with_capacity(17);
            bkey.push(b'B');
            bkey.extend_from_slice(&default_id);
            if let Ok(Some(rec)) = dir.get(&bkey)
                && rec.len() >= 43
                && let Ok(arr) = <[u8; 8]>::try_from(&rec[35..43])
            {
                data_root = u64::from_le_bytes(arr);
            }
        }
        HistoryEntry {
            branch_id: default_id,
            commit_seq,
            unix_us: now_unix_us(),
            data_root,
            directory_root,
            extra_databases: Vec::new(),
        }
    }

    /// Validate that a follower's reported state is a strict ancestor of `primary`.
    /// Fails loudly (`55000`) on any divergence: UUID mismatch, page generation mismatch,
    /// writer epoch mismatch, unknown writer ID, or commit/page regression.
    pub fn validate_follower_lineage(primary: &ReplicationIdentity, follower: &HelloMsg) -> Result<()> {
        if follower.db_uuid != primary.db_uuid {
            return Err(diverged_err(format!(
                "replication source diverged: database UUID mismatch (primary {}, follower {})",
                hex16(&primary.db_uuid),
                hex16(&follower.db_uuid)
            )));
        }
        if follower.page_generation != primary.page_generation {
            return Err(diverged_err(format!(
                "replication source diverged: page generation mismatch (primary {}, follower {})",
                primary.page_generation, follower.page_generation
            )));
        }
        if follower.writer_epoch != primary.writer_epoch {
            return Err(diverged_err(format!(
                "replication source diverged: writer epoch mismatch (primary {}, follower {}); stale primary cannot silently rejoin",
                primary.writer_epoch, follower.writer_epoch
            )));
        }
        if follower.commit_seq > primary.commit_seq {
            return Err(diverged_err(format!(
                "replication source diverged: follower commit {} is ahead of primary commit {}",
                follower.commit_seq, primary.commit_seq
            )));
        }
        if follower.page_count > primary.page_count {
            return Err(diverged_err(format!(
                "replication source diverged: follower page_count {} exceeds primary page_count {}",
                follower.page_count, primary.page_count
            )));
        }
        if follower.writer_id == [0u8; 16] {
            return Err(diverged_err("replication source diverged: follower reported empty writer_id"));
        }
        if follower.writer_id == primary.writer_id {
            return Ok(());
        }
        match primary.writer_history.iter().find(|e| e.writer_id == follower.writer_id) {
            Some(entry) if follower.commit_seq <= entry.max_commit_seq => Ok(()),
            Some(entry) => Err(diverged_err(format!(
                "replication source diverged: follower writer {} reached commit {}, above lineage cap {}",
                hex16(&follower.writer_id),
                follower.commit_seq,
                entry.max_commit_seq
            ))),
            None => Err(diverged_err(format!(
                "replication source diverged: writer id {} is not in primary lineage",
                hex16(&follower.writer_id)
            ))),
        }
    }

    /// Verify whether a stale primary identity would be rejected by a promoted primary.
    pub fn validate_stale_primary_rejoin(promoted: &ReplicationIdentity, stale: &ReplicationIdentity) -> Result<()> {
        validate_follower_lineage(
            promoted,
            &HelloMsg {
                protocol_version: REPL_PROTOCOL_VERSION,
                standby_id: stale.writer_id,
                has_state: true,
                db_uuid: stale.db_uuid,
                writer_id: stale.writer_id,
                writer_epoch: stale.writer_epoch,
                page_generation: stale.page_generation,
                commit_seq: stale.commit_seq,
                page_count: stale.page_count,
                allow_full_copy: false,
            },
        )
    }

    // ---- Wire frame codec ----

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct HelloMsg {
        pub protocol_version: u32,
        pub standby_id: [u8; 16],
        pub has_state: bool,
        pub db_uuid: [u8; 16],
        pub writer_id: [u8; 16],
        pub writer_epoch: u64,
        pub page_generation: u64,
        pub commit_seq: u64,
        pub page_count: u64,
        pub allow_full_copy: bool,
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(crate) struct AckMsg {
        pub(crate) commit_seq: u64,
        pub(crate) flushed_page_count: u64,
        pub(crate) writer_epoch: u64,
        pub(crate) standby_id: [u8; 16],
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(crate) struct WelcomeMsg {
        pub(crate) protocol_version: u32,
        pub(crate) page_size: u32,
        pub(crate) db_uuid: [u8; 16],
        pub(crate) writer_id: [u8; 16],
        pub(crate) writer_epoch: u64,
        pub(crate) page_generation: u64,
        pub(crate) commit_seq: u64,
        pub(crate) page_count: u64,
        pub(crate) mode: u8,
        pub(crate) writer_history: Vec<WriterHistoryEntry>,
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(crate) struct CommitBatchMsg {
        pub(crate) commit_seq: u64,
        pub(crate) page_count: u64,
        pub(crate) directory_root: u64,
        pub(crate) superblock_image: Vec<u8>,
        pub(crate) writer_id: [u8; 16],
        pub(crate) writer_epoch: u64,
        pub(crate) page_generation: u64,
        pub(crate) pages_sent: u64,
        pub(crate) history_entries: Vec<HistoryEntry>,
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(crate) enum ReplFrame {
        Hello(HelloMsg),
        Ack(AckMsg),
        Ping,
        Bye,
        Welcome(WelcomeMsg),
        PageData { page_id: u64, raw: Vec<u8> },
        CommitBatch(CommitBatchMsg),
        Error { sqlstate: String, message: String },
    }

    fn frame_checksum(tag: u8, len_be: [u8; 4], payload: &[u8]) -> [u8; 8] {
        let mut h = Sha256::new();
        h.update([tag]);
        h.update(len_be);
        h.update(payload);
        let digest = h.finalize();
        let mut out = [0u8; 8];
        out.copy_from_slice(&digest[..8]);
        out
    }

    fn write_frame(stream: &mut impl Write, tag: u8, payload: &[u8]) -> Result<()> {
        if payload.len() > MAX_REPL_FRAME_LEN {
            return Err(protocol_err(format!("replication frame exceeds {} bytes", MAX_REPL_FRAME_LEN)));
        }
        let len_be = (payload.len() as u32).to_be_bytes();
        let csum = frame_checksum(tag, len_be, payload);
        stream.write_all(&[tag]).map_err(|e| PgError::io("replication write", &e))?;
        stream.write_all(&len_be).map_err(|e| PgError::io("replication write", &e))?;
        stream.write_all(&csum).map_err(|e| PgError::io("replication write", &e))?;
        if !payload.is_empty() {
            stream.write_all(payload).map_err(|e| PgError::io("replication write", &e))?;
        }
        Ok(())
    }

    enum RawPoll {
        Ready(u8, Vec<u8>),
        TimedOut,
        Eof,
    }

    fn read_frame_raw_poll(stream: &mut impl Read) -> Result<RawPoll> {
        let mut tag = [0u8; 1];
        loop {
            match stream.read(&mut tag) {
                Ok(0) => return Ok(RawPoll::Eof),
                Ok(_) => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                    return Ok(RawPoll::TimedOut);
                }
                Err(e) => return Err(PgError::io("replication read", &e)),
            }
        }
        let mut len_be = [0u8; 4];
        stream.read_exact(&mut len_be).map_err(|e| PgError::io("replication read", &e))?;
        let len = u32::from_be_bytes(len_be) as usize;
        if len > MAX_REPL_FRAME_LEN {
            return Err(protocol_err(format!("replication frame length {len} exceeds limit")));
        }
        let mut stored = [0u8; 8];
        stream.read_exact(&mut stored).map_err(|e| PgError::io("replication read", &e))?;
        let mut payload = vec![0u8; len];
        if len > 0 {
            stream.read_exact(&mut payload).map_err(|e| PgError::io("replication read", &e))?;
        }
        let computed = frame_checksum(tag[0], len_be, &payload);
        if computed != stored {
            return Err(PgError::corruption("replication frame checksum mismatch"));
        }
        Ok(RawPoll::Ready(tag[0], payload))
    }

    fn read_frame_raw(stream: &mut impl Read) -> Result<Option<(u8, Vec<u8>)>> {
        match read_frame_raw_poll(stream)? {
            RawPoll::Ready(tag, payload) => Ok(Some((tag, payload))),
            RawPoll::Eof => Ok(None),
            RawPoll::TimedOut => Err(PgError::io(
                "replication read",
                &io::Error::new(io::ErrorKind::TimedOut, "replication read timed out"),
            )),
        }
    }

    fn send_repl_frame(stream: &mut impl Write, frame: &ReplFrame) -> Result<()> {
        match frame {
            ReplFrame::Hello(h) => {
                let mut p = Vec::with_capacity(82);
                p.extend_from_slice(&h.protocol_version.to_be_bytes());
                p.extend_from_slice(&h.standby_id);
                p.push(u8::from(h.has_state));
                p.extend_from_slice(&h.db_uuid);
                p.extend_from_slice(&h.writer_id);
                p.extend_from_slice(&h.writer_epoch.to_be_bytes());
                p.extend_from_slice(&h.page_generation.to_be_bytes());
                p.extend_from_slice(&h.commit_seq.to_be_bytes());
                p.extend_from_slice(&h.page_count.to_be_bytes());
                p.push(u8::from(h.allow_full_copy));
                write_frame(stream, TAG_HELLO, &p)
            }
            ReplFrame::Ack(a) => {
                let mut p = Vec::with_capacity(40);
                p.extend_from_slice(&a.commit_seq.to_be_bytes());
                p.extend_from_slice(&a.flushed_page_count.to_be_bytes());
                p.extend_from_slice(&a.writer_epoch.to_be_bytes());
                p.extend_from_slice(&a.standby_id);
                write_frame(stream, TAG_ACK, &p)
            }
            ReplFrame::Ping => write_frame(stream, TAG_PING, &[]),
            ReplFrame::Bye => write_frame(stream, TAG_BYE, &[]),
            ReplFrame::Welcome(w) => {
                let mut p = Vec::with_capacity(77 + w.writer_history.len() * 24);
                p.extend_from_slice(&w.protocol_version.to_be_bytes());
                p.extend_from_slice(&w.page_size.to_be_bytes());
                p.extend_from_slice(&w.db_uuid);
                p.extend_from_slice(&w.writer_id);
                p.extend_from_slice(&w.writer_epoch.to_be_bytes());
                p.extend_from_slice(&w.page_generation.to_be_bytes());
                p.extend_from_slice(&w.commit_seq.to_be_bytes());
                p.extend_from_slice(&w.page_count.to_be_bytes());
                p.push(w.mode);
                let hist = encode_writer_history(&w.writer_history);
                p.extend_from_slice(&hist);
                write_frame(stream, TAG_WELCOME, &p)
            }
            ReplFrame::PageData { page_id, raw } => {
                let mut p = Vec::with_capacity(8 + raw.len());
                p.extend_from_slice(&page_id.to_be_bytes());
                p.extend_from_slice(raw);
                write_frame(stream, TAG_PAGE_DATA, &p)
            }
            ReplFrame::CommitBatch(b) => {
                let mut p = Vec::with_capacity(76 + b.superblock_image.len() + b.history_entries.len() * 64);
                p.extend_from_slice(&b.commit_seq.to_be_bytes());
                p.extend_from_slice(&b.page_count.to_be_bytes());
                p.extend_from_slice(&b.directory_root.to_be_bytes());
                p.extend_from_slice(&b.writer_id);
                p.extend_from_slice(&b.writer_epoch.to_be_bytes());
                p.extend_from_slice(&b.page_generation.to_be_bytes());
                p.extend_from_slice(&b.pages_sent.to_be_bytes());
                p.extend_from_slice(&(b.superblock_image.len() as u32).to_be_bytes());
                p.extend_from_slice(&b.superblock_image);
                p.extend_from_slice(&(b.history_entries.len() as u32).to_be_bytes());
                for h in &b.history_entries {
                    let enc = encode_history_entry(h);
                    p.extend_from_slice(&(enc.len() as u32).to_be_bytes());
                    p.extend_from_slice(&enc);
                }
                write_frame(stream, TAG_COMMIT_BATCH, &p)
            }
            ReplFrame::Error { sqlstate, message } => {
                let mut code = [b'X'; 5];
                for (dst, src) in code.iter_mut().zip(sqlstate.bytes()) {
                    *dst = src;
                }
                let mut p = Vec::with_capacity(5 + message.len());
                p.extend_from_slice(&code);
                p.extend_from_slice(message.as_bytes());
                write_frame(stream, TAG_ERROR, &p)
            }
        }
    }

    fn recv_repl_frame_poll(stream: &mut impl Read) -> Result<Option<Option<ReplFrame>>> {
        match read_frame_raw_poll(stream)? {
            RawPoll::TimedOut => Ok(Some(None)),
            RawPoll::Eof => Ok(None),
            RawPoll::Ready(tag, payload) => decode_repl_frame(tag, &payload).map(|f| Some(Some(f))),
        }
    }

    fn recv_repl_frame(stream: &mut impl Read) -> Result<Option<ReplFrame>> {
        let Some((tag, payload)) = read_frame_raw(stream)? else {
            return Ok(None);
        };
        decode_repl_frame(tag, &payload).map(Some)
    }

    fn decode_repl_frame(tag: u8, payload: &[u8]) -> Result<ReplFrame> {
        let mut pos = 0;
        let frame = match tag {
            TAG_HELLO => {
                let protocol_version = read_u32_be(payload, &mut pos)?;
                let standby_id = read_arr::<16>(payload, &mut pos)?;
                let has_state = read_u8(payload, &mut pos)? != 0;
                let db_uuid = read_arr::<16>(payload, &mut pos)?;
                let writer_id = read_arr::<16>(payload, &mut pos)?;
                let writer_epoch = read_u64_be(payload, &mut pos)?;
                let page_generation = read_u64_be(payload, &mut pos)?;
                let commit_seq = read_u64_be(payload, &mut pos)?;
                let page_count = read_u64_be(payload, &mut pos)?;
                let allow_full_copy = read_u8(payload, &mut pos)? != 0;
                if pos != payload.len() {
                    return Err(protocol_err("trailing bytes in Hello frame"));
                }
                ReplFrame::Hello(HelloMsg {
                    protocol_version,
                    standby_id,
                    has_state,
                    db_uuid,
                    writer_id,
                    writer_epoch,
                    page_generation,
                    commit_seq,
                    page_count,
                    allow_full_copy,
                })
            }
            TAG_ACK => {
                let commit_seq = read_u64_be(payload, &mut pos)?;
                let flushed_page_count = read_u64_be(payload, &mut pos)?;
                let writer_epoch = read_u64_be(payload, &mut pos)?;
                let standby_id = read_arr::<16>(payload, &mut pos)?;
                if pos != payload.len() {
                    return Err(protocol_err("trailing bytes in Ack frame"));
                }
                ReplFrame::Ack(AckMsg { commit_seq, flushed_page_count, writer_epoch, standby_id })
            }
            TAG_PING => ReplFrame::Ping,
            TAG_BYE => ReplFrame::Bye,
            TAG_WELCOME => {
                let protocol_version = read_u32_be(payload, &mut pos)?;
                let page_size = read_u32_be(payload, &mut pos)?;
                let db_uuid = read_arr::<16>(payload, &mut pos)?;
                let writer_id = read_arr::<16>(payload, &mut pos)?;
                let writer_epoch = read_u64_be(payload, &mut pos)?;
                let page_generation = read_u64_be(payload, &mut pos)?;
                let commit_seq = read_u64_be(payload, &mut pos)?;
                let page_count = read_u64_be(payload, &mut pos)?;
                let mode = read_u8(payload, &mut pos)?;
                let writer_history = decode_writer_history(&payload[pos..])?;
                ReplFrame::Welcome(WelcomeMsg {
                    protocol_version,
                    page_size,
                    db_uuid,
                    writer_id,
                    writer_epoch,
                    page_generation,
                    commit_seq,
                    page_count,
                    mode,
                    writer_history,
                })
            }
            TAG_PAGE_DATA => {
                let page_id = read_u64_be(payload, &mut pos)?;
                let raw = payload[pos..].to_vec();
                ReplFrame::PageData { page_id, raw }
            }
            TAG_COMMIT_BATCH => {
                let commit_seq = read_u64_be(payload, &mut pos)?;
                let page_count = read_u64_be(payload, &mut pos)?;
                let directory_root = read_u64_be(payload, &mut pos)?;
                let writer_id = read_arr::<16>(payload, &mut pos)?;
                let writer_epoch = read_u64_be(payload, &mut pos)?;
                let page_generation = read_u64_be(payload, &mut pos)?;
                let pages_sent = read_u64_be(payload, &mut pos)?;
                let sb_len = read_u32_be(payload, &mut pos)? as usize;
                if sb_len != SUPERBLOCK_SLOT_SIZE {
                    return Err(protocol_err(format!("invalid superblock image length {sb_len}")));
                }
                let superblock_image = read_bytes(payload, &mut pos, sb_len)?.to_vec();
                let hcount = read_u32_be(payload, &mut pos)? as usize;
                if hcount > 100_000 {
                    return Err(protocol_err("too many history entries in CommitBatch"));
                }
                let mut history_entries = Vec::with_capacity(hcount);
                for _ in 0..hcount {
                    let elen = read_u32_be(payload, &mut pos)? as usize;
                    let enc = read_bytes(payload, &mut pos, elen)?;
                    history_entries.push(decode_history_entry(enc)?);
                }
                if pos != payload.len() {
                    return Err(protocol_err("trailing bytes in CommitBatch frame"));
                }
                ReplFrame::CommitBatch(CommitBatchMsg {
                    commit_seq,
                    page_count,
                    directory_root,
                    superblock_image,
                    writer_id,
                    writer_epoch,
                    page_generation,
                    pages_sent,
                    history_entries,
                })
            }
            TAG_ERROR => {
                let code = read_arr::<5>(payload, &mut pos)?;
                let sqlstate = std::str::from_utf8(&code).unwrap_or("XX000").to_string();
                let message = String::from_utf8(payload[pos..].to_vec())
                    .map_err(|_| protocol_err("invalid UTF-8 in replication error message"))?;
                ReplFrame::Error { sqlstate, message }
            }
            other => return Err(protocol_err(format!("unknown replication frame tag 0x{other:02x}"))),
        };
        Ok(frame)
    }

    // ---- SyncAckHub (never acquires the primary's writer mutex) ----

    #[derive(Debug, Default)]
    struct SyncAckState {
        latest_commit_seq: u64,
        standby_flushed: HashMap<[u8; 16], u64>,
        stop: bool,
    }

    /// Coordinates commit wakeups and synchronous standby flush acknowledgments using its own
    /// `Mutex` + `Condvar`, completely independent of the container's writer mutex.
    #[derive(Debug, Default)]
    pub struct SyncAckHub {
        state: Mutex<SyncAckState>,
        cv: Condvar,
    }

    impl SyncAckHub {
        pub fn new() -> Arc<Self> {
            Arc::new(Self::default())
        }

        /// Notify replication senders that the primary committed `commit_seq` (writer lock already released).
        pub fn notify_primary_commit(&self, commit_seq: u64) {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if commit_seq > st.latest_commit_seq {
                st.latest_commit_seq = commit_seq;
            }
            self.cv.notify_all();
        }

        /// Wait briefly for `latest_commit_seq > after_seq` or shutdown.
        pub(crate) fn wait_for_commit_advance(&self, after_seq: u64, timeout: Duration) -> bool {
            let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.stop || guard.latest_commit_seq > after_seq {
                return !guard.stop;
            }
            let (guard, _) = self.cv.wait_timeout(guard, timeout).unwrap_or_else(|e| e.into_inner());
            !guard.stop
        }

        /// Record a durable flush ack from a connected standby matching `expected_epoch`.
        pub fn record_ack(&self, standby_id: [u8; 16], writer_epoch: u64, expected_epoch: u64, flushed_seq: u64) {
            if writer_epoch != expected_epoch {
                return;
            }
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let entry = st.standby_flushed.entry(standby_id).or_insert(0);
            if flushed_seq > *entry {
                *entry = flushed_seq;
                self.cv.notify_all();
            }
        }

        /// Wait until `min_standbys` standbys have durably flushed `commit_seq`.
        /// Never acquires the primary's writer mutex so concurrent writers make progress.
        pub fn wait_for_sync_ack(&self, commit_seq: u64, mode: &SyncReplMode) -> Result<SyncAckResult> {
            let (min_standbys, timeout) = match mode {
                SyncReplMode::Async => {
                    return Ok(SyncAckResult { commit_seq, acked_standbys: 0, waited: Duration::ZERO });
                }
                SyncReplMode::Sync { min_standbys, timeout } => (*min_standbys, *timeout),
            };
            if min_standbys == 0 {
                return Ok(SyncAckResult { commit_seq, acked_standbys: 0, waited: Duration::ZERO });
            }
            let start = Instant::now();
            let deadline = start + timeout;
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                let acked = guard.standby_flushed.values().filter(|&&s| s >= commit_seq).count();
                if acked >= min_standbys {
                    return Ok(SyncAckResult {
                        commit_seq,
                        acked_standbys: acked,
                        waited: start.elapsed(),
                    });
                }
                if guard.stop {
                    return Err(PgError::new(
                        SqlState::ADMIN_SHUTDOWN,
                        format!("server shutting down while waiting for synchronous standby acknowledgment of commit {commit_seq}"),
                    ));
                }
                let now = Instant::now();
                if now >= deadline {
                    return Err(PgError::new(
                        SqlState::QUERY_CANCELED,
                        format!(
                            "timed out waiting for synchronous standby acknowledgment of commit {commit_seq} (acked {acked}/{min_standbys})"
                        ),
                    ));
                }
                let (next, _) = self
                    .cv
                    .wait_timeout(guard, deadline - now)
                    .unwrap_or_else(|e| e.into_inner());
                guard = next;
            }
        }

        pub fn standby_positions(&self) -> Vec<([u8; 16], u64)> {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let mut out: Vec<_> = st.standby_flushed.iter().map(|(&k, &v)| (k, v)).collect();
            out.sort_unstable();
            out
        }

        pub fn request_stop(&self) {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.stop = true;
            self.cv.notify_all();
        }

        pub fn is_stopping(&self) -> bool {
            self.state.lock().unwrap_or_else(|e| e.into_inner()).stop
        }
    }

    // ---- Primary replication streaming server ----

    /// Primary-side TCP streaming server shipping reachable new pages and history entries.
    pub struct ReplicationServer {
        db: Database,
        cfg: ReplicationServerConfig,
        addr: SocketAddr,
        identity: ReplicationIdentity,
        hub: Arc<SyncAckHub>,
        stop: Arc<AtomicBool>,
        accept_thread: Mutex<Option<JoinHandle<()>>>,
        workers: Arc<Mutex<Vec<JoinHandle<()>>>>,
    }

    impl ReplicationServer {
        pub fn start(db: Database, cfg: ReplicationServerConfig) -> Result<Self> {
            let identity = init_primary_identity(&db)?;
            let bind_host = if cfg.host.eq_ignore_ascii_case("localhost") {
                "127.0.0.1"
            } else {
                cfg.host.trim_start_matches('[').trim_end_matches(']')
            };
            let listener = TcpListener::bind((bind_host, cfg.port)).map_err(|e| {
                let msg = if e.kind() == io::ErrorKind::AddrInUse {
                    format!("could not bind replication listener {}:{}: address in use", cfg.host, cfg.port)
                } else {
                    format!("could not bind replication listener {}:{}: {e}", cfg.host, cfg.port)
                };
                PgError::new(SqlState::IO_ERROR, msg)
            })?;
            listener
                .set_nonblocking(true)
                .map_err(|e| PgError::io("replication listener nonblocking", &e))?;
            let addr = listener.local_addr().map_err(|e| PgError::io("replication local_addr", &e))?;
            let hub = SyncAckHub::new();
            hub.notify_primary_commit(identity.commit_seq);
            let stop = Arc::new(AtomicBool::new(false));
            let workers: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));

            let t_db = db.clone();
            let t_cfg = cfg.clone();
            let t_hub = Arc::clone(&hub);
            let t_stop = Arc::clone(&stop);
            let t_workers = Arc::clone(&workers);
            let initial_epoch = identity.writer_epoch;
            let accept_thread = std::thread::Builder::new()
                .name("pgarbor-repl-accept".to_string())
                .spawn(move || {
                    while !t_stop.load(Ordering::Acquire) {
                        match listener.accept() {
                            Ok((stream, _peer)) => {
                                if stream.set_nonblocking(false).is_err() || stream.set_nodelay(true).is_err() {
                                    continue;
                                }
                                if t_workers.lock().unwrap_or_else(|e| e.into_inner()).len() >= t_cfg.max_standbys {
                                    continue;
                                }
                                let w_db = t_db.clone();
                                let w_cfg = t_cfg.clone();
                                let w_hub = Arc::clone(&t_hub);
                                let w_stop = Arc::clone(&t_stop);
                                if let Ok(h) = std::thread::Builder::new()
                                    .name("pgarbor-repl-sender".to_string())
                                    .spawn(move || {
                                        if let Err(err) = serve_standby_stream(
                                            w_db,
                                            w_cfg,
                                            w_hub,
                                            w_stop,
                                            stream,
                                            initial_epoch,
                                        ) {
                                            eprintln!("pgarbor-repl: stream ended: {}", err.message);
                                        }
                                    })
                                {
                                    t_workers.lock().unwrap_or_else(|e| e.into_inner()).push(h);
                                }
                            }
                            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                                std::thread::sleep(Duration::from_millis(25));
                            }
                            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                            Err(_) => {
                                std::thread::sleep(Duration::from_millis(50));
                            }
                        }
                    }
                })
                .map_err(|e| PgError::new(SqlState::INTERNAL_ERROR, format!("could not spawn replication accept thread: {e}")))?;

            Ok(Self {
                db,
                cfg,
                addr,
                identity,
                hub,
                stop,
                accept_thread: Mutex::new(Some(accept_thread)),
                workers,
            })
        }

        pub fn local_addr(&self) -> SocketAddr {
            self.addr
        }

        pub fn url(&self) -> String {
            let host = if self.addr.ip().is_unspecified() {
                "127.0.0.1".to_string()
            } else {
                self.addr.ip().to_string()
            };
            let host = if host.contains(':') { format!("[{host}]") } else { host };
            format!("pgarbor-repl://{host}:{}", self.addr.port())
        }

        pub fn identity(&self) -> &ReplicationIdentity {
            &self.identity
        }

        pub fn hub(&self) -> Arc<SyncAckHub> {
            Arc::clone(&self.hub)
        }

        /// Signal replication senders that a new commit is durable (call AFTER releasing the writer mutex).
        pub fn notify_commit(&self, commit_seq: u64) {
            self.hub.notify_primary_commit(commit_seq);
        }

        /// Wait for synchronous standby flush acknowledgment according to `cfg.sync_mode`.
        /// Never acquires the primary's writer mutex.
        pub fn wait_for_sync_ack(&self, commit_seq: u64) -> Result<SyncAckResult> {
            self.hub.wait_for_sync_ack(commit_seq, &self.cfg.sync_mode)
        }

        /// Commit a SQL statement? Callers run their write commit on `db`, release the writer lock,
        /// then call `notify_commit(seq)` and `wait_for_sync_ack(seq)`.
        pub fn latest_commit_seq(&self) -> u64 {
            self.db.engine().container().commit_seq().0
        }

        pub fn shutdown(&self) -> Result<()> {
            self.stop.store(true, Ordering::Release);
            self.hub.request_stop();
            if let Some(h) = self.accept_thread.lock().unwrap_or_else(|e| e.into_inner()).take() {
                let _ = h.join();
            }
            let handles = std::mem::take(&mut *self.workers.lock().unwrap_or_else(|e| e.into_inner()));
            for h in handles {
                let _ = h.join();
            }
            Ok(())
        }
    }

    impl Drop for ReplicationServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            self.hub.request_stop();
        }
    }

    fn send_error_and_flush(stream: &mut TcpStream, err: &PgError) {
        let _ = send_repl_frame(
            stream,
            &ReplFrame::Error { sqlstate: err.sqlstate.code().to_string(), message: err.message.clone() },
        );
        let _ = stream.flush();
    }

    fn serve_standby_stream(
        db: Database,
        cfg: ReplicationServerConfig,
        hub: Arc<SyncAckHub>,
        stop: Arc<AtomicBool>,
        mut stream: TcpStream,
        expected_epoch: u64,
    ) -> Result<()> {
        let _ = stream.set_read_timeout(Some(cfg.io_timeout));
        let _ = stream.set_write_timeout(Some(cfg.io_timeout));

        let mut magic = [0u8; 8];
        stream.read_exact(&mut magic).map_err(|e| PgError::io("replication greeting read", &e))?;
        if magic != REPL_MAGIC {
            let err = protocol_err("invalid replication greeting magic");
            send_error_and_flush(&mut stream, &err);
            return Err(err);
        }
        stream.write_all(&REPL_MAGIC).map_err(|e| PgError::io("replication greeting write", &e))?;
        stream.flush().map_err(|e| PgError::io("replication greeting flush", &e))?;

        let hello = match recv_repl_frame(&mut stream)? {
            Some(ReplFrame::Hello(h)) => h,
            Some(_) => {
                let err = protocol_err("expected Hello frame");
                send_error_and_flush(&mut stream, &err);
                return Err(err);
            }
            None => return Ok(()),
        };
        if hello.protocol_version != REPL_PROTOCOL_VERSION {
            let err = PgError::new(
                SqlState::FEATURE_NOT_SUPPORTED,
                format!("unsupported replication protocol version {}", hello.protocol_version),
            );
            send_error_and_flush(&mut stream, &err);
            return Err(err);
        }

        let primary_id = read_identity(&db)?;
        let mode = if !hello.has_state {
            MODE_FULL
        } else {
            match validate_follower_lineage(&primary_id, &hello) {
                Ok(()) => MODE_INCREMENTAL,
                Err(_err) if hello.allow_full_copy && cfg.allow_full_copy_fallback => MODE_FULL,
                Err(err) => {
                    send_error_and_flush(&mut stream, &err);
                    return Err(err);
                }
            }
        };

        let page_size = db.engine().container().page_size();
        send_repl_frame(
            &mut stream,
            &ReplFrame::Welcome(WelcomeMsg {
                protocol_version: REPL_PROTOCOL_VERSION,
                page_size,
                db_uuid: primary_id.db_uuid,
                writer_id: primary_id.writer_id,
                writer_epoch: primary_id.writer_epoch,
                page_generation: primary_id.page_generation,
                commit_seq: primary_id.commit_seq,
                page_count: primary_id.page_count,
                mode,
                writer_history: primary_id.writer_history.clone(),
            }),
        )?;
        stream.flush().map_err(|e| PgError::io("replication welcome flush", &e))?;

        // Dedicated reader thread processes Ack/Bye frames immediately while sender streams/waits.
        let mut ack_stream = stream.try_clone().map_err(|e| PgError::io("replication clone stream", &e))?;
        let _ = ack_stream.set_read_timeout(Some(Duration::from_millis(100)));
        let r_hub = Arc::clone(&hub);
        let r_stop = Arc::clone(&stop);
        let conn_closed = Arc::new(AtomicBool::new(false));
        let r_closed = Arc::clone(&conn_closed);
        let reader_handle = std::thread::Builder::new()
            .name("pgarbor-repl-ack-reader".to_string())
            .spawn(move || {
                while !r_stop.load(Ordering::Acquire) && !r_closed.load(Ordering::Acquire) {
                    match recv_repl_frame_poll(&mut ack_stream) {
                        Ok(Some(Some(ReplFrame::Ack(ack)))) => {
                            r_hub.record_ack(ack.standby_id, ack.writer_epoch, expected_epoch, ack.commit_seq);
                        }
                        Ok(Some(Some(ReplFrame::Ping))) | Ok(Some(None)) => {}
                        Ok(Some(Some(ReplFrame::Bye))) | Ok(None) => {
                            r_closed.store(true, Ordering::Release);
                            break;
                        }
                        Ok(Some(Some(_))) => {}
                        Err(_) => {
                            r_closed.store(true, Ordering::Release);
                            break;
                        }
                    }
                }
            })
            .ok();

        let (mut last_seq, mut last_page_count, mut force_full) = if mode == MODE_FULL {
            (0u64, 0u64, true)
        } else {
            (hello.commit_seq, hello.page_count, false)
        };
        let mut last_page_gen = primary_id.page_generation;
        let mut last_epoch = primary_id.writer_epoch;

        let result = (|| -> Result<()> {
            while !stop.load(Ordering::Acquire) && !conn_closed.load(Ordering::Acquire) {
                let snap = db.engine().container().snapshot();
                let sb = *snap.superblock();
                let cur_seq = sb.commit_seq.0;
                if force_full || cur_seq > last_seq {
                    let cur_dir = snap.directory();
                    let id = read_identity_from_kv(&cur_dir, sb.db_uuid.0, cur_seq, sb.page_count)?;
                    if !force_full && (id.page_generation != last_page_gen || id.writer_epoch != last_epoch) {
                        let err = diverged_err(format!(
                            "replication source diverged mid-stream: epoch {}->{}, page_gen {}->{}",
                            last_epoch, id.writer_epoch, last_page_gen, id.page_generation
                        ));
                        send_error_and_flush(&mut stream, &err);
                        return Err(err);
                    }
                    if !force_full && sb.page_count < last_page_count {
                        let err = diverged_err(format!(
                            "replication source diverged mid-stream: page_count decreased {} -> {}",
                            last_page_count, sb.page_count
                        ));
                        send_error_and_flush(&mut stream, &err);
                        return Err(err);
                    }

                    let pager = snap.pager();
                    let read_raw = |pid: u64| pager.read_raw(PageId(pid));
                    let reachable = trace_reachable_from_roots(
                        sb.page_size,
                        sb.page_count,
                        &[sb.directory_root.0],
                        &read_raw,
                    )?;
                    let min_page = if force_full { 1 } else { last_page_count.saturating_add(1) };
                    let mut to_send: Vec<u64> = reachable.into_iter().filter(|&pid| pid >= min_page).collect();
                    to_send.sort_unstable();

                    for pid in &to_send {
                        let raw = pager.read_raw(PageId(*pid))?;
                        send_repl_frame(&mut stream, &ReplFrame::PageData { page_id: *pid, raw })?;
                    }
                    let mut history_entries = read_history_entries_after(&cur_dir, last_seq, cur_seq)?;
                    if !history_entries.iter().any(|h| h.commit_seq == cur_seq) {
                        history_entries.push(synthesize_history_entry(&cur_dir, cur_seq, sb.directory_root.0));
                    }
                    let sb_image = sb.encode()?;
                    send_repl_frame(
                        &mut stream,
                        &ReplFrame::CommitBatch(CommitBatchMsg {
                            commit_seq: cur_seq,
                            page_count: sb.page_count,
                            directory_root: sb.directory_root.0,
                            superblock_image: sb_image,
                            writer_id: id.writer_id,
                            writer_epoch: id.writer_epoch,
                            page_generation: id.page_generation,
                            pages_sent: to_send.len() as u64,
                            history_entries,
                        }),
                    )?;
                    stream.flush().map_err(|e| PgError::io("replication batch flush", &e))?;
                    last_seq = cur_seq;
                    last_page_count = sb.page_count;
                    last_page_gen = id.page_generation;
                    last_epoch = id.writer_epoch;
                    force_full = false;
                    continue;
                }
                hub.wait_for_commit_advance(last_seq, cfg.poll_interval);
            }
            Ok(())
        })();

        conn_closed.store(true, Ordering::Release);
        if let Some(rh) = reader_handle {
            let _ = rh.join();
        }
        result
    }

    // ---- Standby sidecar lock, state, and durable history ----

    fn acquire_standby_lock(data_path: &Path) -> Result<File> {
        let lock_path = sibling_path(data_path, STANDBY_LOCK_SUFFIX);
        let file = FsOpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|e| PgError::io(&format!("could not open standby lock \"{}\"", lock_path.display()), &e))?;
        match file.try_lock() {
            Ok(()) => Ok(file),
            Err(std::fs::TryLockError::WouldBlock) => Err(PgError::new(
                SqlState::OBJECT_IN_USE,
                format!("standby data file \"{}\" is already managed by a running standby process", data_path.display()),
            )),
            Err(std::fs::TryLockError::Error(e)) => {
                Err(PgError::io(&format!("could not lock standby \"{}\"", lock_path.display()), &e))
            }
        }
    }

    #[derive(Clone, Debug)]
    struct StandbySidecar {
        standby_id: [u8; 16],
        db_uuid: [u8; 16],
        writer_id: [u8; 16],
        writer_epoch: u64,
        page_generation: u64,
        commit_seq: u64,
        page_count: u64,
    }

    fn write_sidecar(data_path: &Path, sc: &StandbySidecar) -> Result<()> {
        let path = sibling_path(data_path, STANDBY_STATE_SUFFIX);
        let tmp = sibling_path(data_path, ".standby-state.tmp");
        let mut buf = Vec::with_capacity(88);
        buf.extend_from_slice(&STATE_MAGIC);
        buf.extend_from_slice(&sc.standby_id);
        buf.extend_from_slice(&sc.db_uuid);
        buf.extend_from_slice(&sc.writer_id);
        buf.extend_from_slice(&sc.writer_epoch.to_le_bytes());
        buf.extend_from_slice(&sc.page_generation.to_le_bytes());
        buf.extend_from_slice(&sc.commit_seq.to_le_bytes());
        buf.extend_from_slice(&sc.page_count.to_le_bytes());
        let csum = crc32c(&buf);
        buf.extend_from_slice(&csum.to_le_bytes());
        let mut f = FsOpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp)
            .map_err(|e| PgError::io("standby state write", &e))?;
        f.write_all(&buf).map_err(|e| PgError::io("standby state write", &e))?;
        f.sync_data().map_err(|e| PgError::io("standby state sync", &e))?;
        drop(f);
        std::fs::rename(&tmp, &path).map_err(|e| PgError::io("standby state rename", &e))?;
        sync_dir(&parent_dir(&path)).map_err(|e| PgError::io("standby state dir sync", &e))?;
        Ok(())
    }

    fn read_sidecar(data_path: &Path) -> Result<Option<StandbySidecar>> {
        let path = sibling_path(data_path, STANDBY_STATE_SUFFIX);
        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(PgError::io("standby state read", &e)),
        };
        if bytes.len() != 92 || bytes[..8] != STATE_MAGIC {
            return Err(PgError::corruption("standby state file is corrupt"));
        }
        let stored_crc = u32::from_le_bytes([bytes[88], bytes[89], bytes[90], bytes[91]]);
        if crc32c(&bytes[..88]) != stored_crc {
            return Err(PgError::corruption("standby state file checksum mismatch"));
        }
        let mut pos = 8;
        Ok(Some(StandbySidecar {
            standby_id: read_arr::<16>(&bytes, &mut pos)?,
            db_uuid: read_arr::<16>(&bytes, &mut pos)?,
            writer_id: read_arr::<16>(&bytes, &mut pos)?,
            writer_epoch: read_u64_le(&bytes, &mut pos)?,
            page_generation: read_u64_le(&bytes, &mut pos)?,
            commit_seq: read_u64_le(&bytes, &mut pos)?,
            page_count: read_u64_le(&bytes, &mut pos)?,
        }))
    }

    fn append_history_file(data_path: &Path, entries: &[HistoryEntry]) -> Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        let path = sibling_path(data_path, STANDBY_HISTORY_SUFFIX);
        let mut file = FsOpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|e| PgError::io("standby history open", &e))?;
        let need_magic = file.metadata().map(|m| m.len()).unwrap_or(0) == 0;
        if need_magic {
            file.write_all(&HISTORY_FILE_MAGIC).map_err(|e| PgError::io("standby history write", &e))?;
        }
        for e in entries {
            let enc = encode_history_entry(e);
            let csum = crc32c(&enc);
            file.write_all(&(enc.len() as u32).to_le_bytes())
                .map_err(|err| PgError::io("standby history write", &err))?;
            file.write_all(&enc).map_err(|err| PgError::io("standby history write", &err))?;
            file.write_all(&csum.to_le_bytes())
                .map_err(|err| PgError::io("standby history write", &err))?;
        }
        file.sync_data().map_err(|e| PgError::io("standby history sync", &e))?;
        Ok(())
    }

    fn read_history_file(data_path: &Path) -> Result<Vec<HistoryEntry>> {
        let path = sibling_path(data_path, STANDBY_HISTORY_SUFFIX);
        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(PgError::io("standby history read", &e)),
        };
        if bytes.is_empty() {
            return Ok(Vec::new());
        }
        if bytes.len() < 8 || bytes[..8] != HISTORY_FILE_MAGIC {
            return Err(PgError::corruption("standby history file has bad magic"));
        }
        let mut pos = 8;
        let mut out = Vec::new();
        while pos < bytes.len() {
            if bytes.len() - pos < 8 {
                break; // Ignore incomplete trailing record after hard kill.
            }
            let len = read_u32_le(&bytes, &mut pos)? as usize;
            if len > MAX_REPL_FRAME_LEN || bytes.len() - pos < len + 4 {
                break;
            }
            let enc = read_bytes(&bytes, &mut pos, len)?;
            let stored = read_u32_le(&bytes, &mut pos)?;
            if crc32c(enc) != stored {
                return Err(PgError::corruption("standby history record checksum mismatch"));
            }
            out.push(decode_history_entry(enc)?);
        }
        Ok(out)
    }

    fn read_active_slot_from_file(path: &Path) -> Result<(usize, RawSuperblock)> {
        let f = FsOpenOptions::new()
            .read(true)
            .open(path)
            .map_err(|e| PgError::io(&format!("could not open \"{}\"", path.display()), &e))?;
        let mut s0 = [0u8; SUPERBLOCK_SLOT_SIZE];
        let mut s1 = [0u8; SUPERBLOCK_SLOT_SIZE];
        let _ = read_fill_at(&f, 0, &mut s0).map_err(|e| PgError::io("read slot 0", &e))?;
        let _ = read_fill_at(&f, SUPERBLOCK_SLOT_SIZE as u64, &mut s1)
            .map_err(|e| PgError::io("read slot 1", &e))?;
        let r0 = decode_raw_superblock(&s0)?;
        let r1 = decode_raw_superblock(&s1)?;
        match (r0, r1) {
            (Some(a), Some(b)) => {
                if a.db_uuid != b.db_uuid || a.page_size != b.page_size {
                    return Err(PgError::corruption("standby superblock slots disagree on identity"));
                }
                if b.commit_seq > a.commit_seq { Ok((1, b)) } else { Ok((0, a)) }
            }
            (Some(a), None) => Ok((0, a)),
            (None, Some(b)) => Ok((1, b)),
            (None, None) => Err(PgError::corruption("standby file has no valid superblock")),
        }
    }

    // ---- Platform hole punching for independent standby reclaim ----

    fn punch_file_range(file: &File, offset: u64, len: u64) -> io::Result<bool> {
        if len == 0 {
            return Ok(true);
        }
        #[cfg(target_os = "macos")]
        {
            use std::os::unix::io::AsRawFd;
            const F_PUNCHHOLE: i32 = 99;
            #[repr(C)]
            struct FPunchHole {
                fp_flags: u32,
                reserved: u32,
                fp_offset: i64,
                fp_length: i64,
            }
            unsafe extern "C" {
                fn fcntl(fd: i32, cmd: i32, ...) -> i32;
            }
            let Ok(off_i64) = i64::try_from(offset) else { return Ok(false) };
            let Ok(len_i64) = i64::try_from(len) else { return Ok(false) };
            let mut arg = FPunchHole {
                fp_flags: 0,
                reserved: 0,
                fp_offset: off_i64,
                fp_length: len_i64,
            };
            // SAFETY: valid file descriptor and live `FPunchHole` struct pointer for the duration of fcntl.
            let rc = unsafe { fcntl(file.as_raw_fd(), F_PUNCHHOLE, &mut arg as *mut FPunchHole) };
            if rc == 0 {
                Ok(true)
            } else {
                let err = io::Error::last_os_error();
                if matches!(err.raw_os_error(), Some(45 | 22)) {
                    // ENOTSUP (45) or EINVAL (22): filesystem cannot punch holes.
                    Ok(false)
                } else {
                    Err(err)
                }
            }
        }
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::io::AsRawFd;
            const FALLOC_FL_KEEP_SIZE: i32 = 0x01;
            const FALLOC_FL_PUNCH_HOLE: i32 = 0x02;
            unsafe extern "C" {
                fn fallocate(fd: i32, mode: i32, offset: i64, len: i64) -> i32;
            }
            let Ok(off_i64) = i64::try_from(offset) else { return Ok(false) };
            let Ok(len_i64) = i64::try_from(len) else { return Ok(false) };
            // SAFETY: valid file descriptor and checked offset/length arguments.
            let rc = unsafe {
                fallocate(
                    file.as_raw_fd(),
                    FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE,
                    off_i64,
                    len_i64,
                )
            };
            if rc == 0 {
                Ok(true)
            } else {
                let err = io::Error::last_os_error();
                if matches!(err.raw_os_error(), Some(95 | 22)) {
                    // EOPNOTSUPP (95) or EINVAL (22).
                    Ok(false)
                } else {
                    Err(err)
                }
            }
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            let _ = (file, offset, len);
            Ok(false)
        }
    }

    struct StandbyReclaimer {
        candidates: BTreeMap<u64, Instant>,
    }

    impl StandbyReclaimer {
        fn new() -> Self {
            Self { candidates: BTreeMap::new() }
        }

        fn run_pass(
            &mut self,
            data_path: &Path,
            pinned_dir_roots: &[u64],
            now: Instant,
            grace: Duration,
            report_only: bool,
        ) -> Result<ReclaimReport> {
            let file = FsOpenOptions::new()
                .read(true)
                .write(!report_only)
                .open(data_path)
                .map_err(|e| PgError::io("standby reclaim open", &e))?;
            let mut s0 = [0u8; SUPERBLOCK_SLOT_SIZE];
            let mut s1 = [0u8; SUPERBLOCK_SLOT_SIZE];
            let _ = read_fill_at(&file, 0, &mut s0).map_err(|e| PgError::io("reclaim read slot 0", &e))?;
            let _ = read_fill_at(&file, SUPERBLOCK_SLOT_SIZE as u64, &mut s1)
                .map_err(|e| PgError::io("reclaim read slot 1", &e))?;
            let sb0 = decode_raw_superblock(&s0)?;
            let sb1 = decode_raw_superblock(&s1)?;
            let active = match (sb0, sb1) {
                (Some(a), Some(b)) => if b.commit_seq > a.commit_seq { b } else { a },
                (Some(a), None) => a,
                (None, Some(b)) => b,
                (None, None) => return Err(PgError::corruption("no valid superblock for reclaim")),
            };
            let mut dir_roots = Vec::with_capacity(2 + pinned_dir_roots.len());
            if let Some(a) = sb0 {
                dir_roots.push(a.directory_root);
            }
            if let Some(b) = sb1 {
                dir_roots.push(b.directory_root);
            }
            dir_roots.extend_from_slice(pinned_dir_roots);
            dir_roots.sort_unstable();
            dir_roots.dedup();

            let ps = active.page_size;
            let page_count = active.page_count;
            let read_raw = |pid: u64| -> Result<Vec<u8>> {
                let mut buf = vec![0u8; ps as usize];
                read_exact_at(&file, page_offset(ps, pid)?, &mut buf)
                    .map_err(|e| PgError::io(&format!("reclaim read page {pid}"), &e))?;
                Ok(buf)
            };
            let reachable = trace_reachable_from_roots(ps, page_count, &dir_roots, &read_raw)?;
            self.candidates.retain(|pid, _| *pid <= page_count && !reachable.contains(pid));
            for pid in 1..=page_count {
                if !reachable.contains(&pid) {
                    self.candidates.entry(pid).or_insert(now);
                }
            }
            let unmarked_pages = self.candidates.len() as u64;
            let ready: Vec<u64> = self
                .candidates
                .iter()
                .filter(|(_, seen)| now.duration_since(**seen) >= grace)
                .map(|(&pid, _)| pid)
                .collect();
            let waiting = unmarked_pages.saturating_sub(ready.len() as u64);

            let mut punched_pages = 0u64;
            let mut punched_bytes = 0u64;
            let mut punch_supported = true;
            if !report_only && !ready.is_empty() {
                // Coalesce contiguous unmarked page IDs into single hole-punch calls.
                let mut i = 0;
                while i < ready.len() {
                    let start_id = ready[i];
                    let mut end_id = start_id;
                    while i + 1 < ready.len() && ready[i + 1] == end_id + 1 {
                        i += 1;
                        end_id = ready[i];
                    }
                    let count = end_id - start_id + 1;
                    let off = page_offset(ps, start_id)?;
                    let len = count.saturating_mul(u64::from(ps));
                    match punch_file_range(&file, off, len) {
                        Ok(true) => {
                            punched_pages += count;
                            punched_bytes += len;
                        }
                        Ok(false) => {
                            punch_supported = false;
                            break;
                        }
                        Err(e) => return Err(PgError::io("standby hole punch", &e)),
                    }
                    i += 1;
                }
                if punch_supported {
                    for pid in &ready {
                        self.candidates.remove(pid);
                    }
                }
            }

            Ok(ReclaimReport {
                total_pages: page_count,
                reachable_pages: reachable.len() as u64,
                unmarked_pages,
                candidates_waiting: waiting,
                punched_pages,
                punched_bytes,
                punch_supported,
                report_only,
            })
        }
    }

    // ---- Standby read-only PostgreSQL v3 listener (swaps read-only Database per batch) ----

    struct StandbyReadServer {
        addr: SocketAddr,
        current: Arc<RwLock<Arc<Shared>>>,
        stop: Arc<AtomicBool>,
        accept_thread: Mutex<Option<JoinHandle<()>>>,
    }

    impl StandbyReadServer {
        fn start(db: Database, cfg: ServerConfig) -> Result<Self> {
            cfg.validate()?;
            let bind_addr = match cfg.listen.first() {
                Some(crate::config::ListenAddr::Tcp { host, port }) => {
                    let h = if host.eq_ignore_ascii_case("localhost") {
                        "127.0.0.1"
                    } else {
                        host.trim_start_matches('[').trim_end_matches(']')
                    };
                    (h.to_string(), *port)
                }
                _ => return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "standby requires a TCP listener")),
            };
            let listener = TcpListener::bind((bind_addr.0.as_str(), bind_addr.1)).map_err(|e| {
                let msg = if e.kind() == io::ErrorKind::AddrInUse {
                    format!("could not bind {}:{}: address in use", bind_addr.0, bind_addr.1)
                } else {
                    format!("could not bind {}:{}: {e}", bind_addr.0, bind_addr.1)
                };
                PgError::new(SqlState::IO_ERROR, msg)
            })?;
            listener.set_nonblocking(true).map_err(|e| PgError::io("standby listener nonblocking", &e))?;
            let addr = listener.local_addr().map_err(|e| PgError::io("standby local_addr", &e))?;
            let mut cfg = cfg;
            if cfg.branch_id.is_none() {
                cfg.branch_id = Some(db.engine().branches().get(&cfg.branch_ref())?.id);
            }
            let current = Arc::new(RwLock::new(Shared::new(db, cfg)));
            let stop = Arc::new(AtomicBool::new(false));
            let t_cur = Arc::clone(&current);
            let t_stop = Arc::clone(&stop);
            let accept_thread = std::thread::Builder::new()
                .name("pgarbor-standby-accept".to_string())
                .spawn(move || {
                    while !t_stop.load(Ordering::Acquire) {
                        match listener.accept() {
                            Ok((stream, _)) => {
                                if stream.set_nonblocking(false).is_err() || stream.set_nodelay(true).is_err() {
                                    continue;
                                }
                                let shared = t_cur.read().unwrap_or_else(|e| e.into_inner()).clone();
                                let Some(permit) = shared.threads.try_acquire() else { continue };
                                let _ = std::thread::Builder::new()
                                    .name("pgarbor-standby-conn".to_string())
                                    .spawn(move || {
                                        crate::connection::serve_connection(
                                            shared,
                                            crate::transport::Stream::Tcp(stream),
                                            permit,
                                        );
                                    });
                            }
                            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                                std::thread::sleep(Duration::from_millis(25));
                            }
                            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                            Err(_) => {
                                std::thread::sleep(Duration::from_millis(50));
                            }
                        }
                    }
                })
                .map_err(|e| PgError::new(SqlState::INTERNAL_ERROR, format!("could not spawn standby accept thread: {e}")))?;
            Ok(Self {
                addr,
                current,
                stop,
                accept_thread: Mutex::new(Some(accept_thread)),
            })
        }

        fn swap_db(&self, new_db: Database) -> Result<()> {
            let old = self.current.read().unwrap_or_else(|e| e.into_inner()).clone();
            let mut cfg = old.config.clone();
            cfg.branch_id = Some(new_db.engine().branches().get(&cfg.branch_ref())?.id);
            let next = Shared::new(new_db, cfg);
            *self.current.write().unwrap_or_else(|e| e.into_inner()) = next;
            Ok(())
        }

        fn current_db(&self) -> Database {
            self.current.read().unwrap_or_else(|e| e.into_inner()).db.clone()
        }

        fn pinned_dir_root(&self) -> u64 {
            self.current
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .db
                .engine()
                .container()
                .superblock()
                .directory_root
                .0
        }

        fn addr(&self) -> SocketAddr {
            self.addr
        }

        fn shutdown(&self) {
            self.stop.store(true, Ordering::Release);
            let cur = self.current.read().unwrap_or_else(|e| e.into_inner()).clone();
            cur.request_stop();
            cur.registry.terminate_all();
            if let Some(h) = self.accept_thread.lock().unwrap_or_else(|e| e.into_inner()).take() {
                let _ = h.join();
            }
            cur.registry.close_all_sockets();
        }
    }

    // ---- StandbyNode ----

    struct StandbyShared {
        data_path: PathBuf,
        status: Mutex<StandbyStatus>,
        history: Mutex<Vec<HistoryEntry>>,
        fatal_error: Mutex<Option<PgError>>,
        reclaimer: Mutex<StandbyReclaimer>,
        read_server: Mutex<Option<StandbyReadServer>>,
        stop: AtomicBool,
        ready_cv: Condvar,
        ready: Mutex<bool>,
    }

    /// Running standby follower: connects to a primary replication stream, applies pages atomically
    /// with CRC32C and lineage checks, serves read-only SQL queries, and runs independent reclaim.
    pub struct StandbyNode {
        shared: Arc<StandbyShared>,
        cfg: StandbyConfig,
        lock_file: Mutex<Option<File>>,
        follower_thread: Mutex<Option<JoinHandle<()>>>,
        reclaim_thread: Mutex<Option<JoinHandle<()>>>,
    }

    impl StandbyNode {
        pub fn start(cfg: StandbyConfig) -> Result<Self> {
            let primary_addr = parse_primary_url(&cfg.primary_url)?;
            let lock_file = acquire_standby_lock(&cfg.data_path)?;
            let existing_sc = read_sidecar(&cfg.data_path)?;
            let standby_id = cfg
                .standby_id
                .or_else(|| existing_sc.as_ref().map(|s| s.standby_id))
                .unwrap_or_else(random_id16);
            let existing_history = read_history_file(&cfg.data_path)?;

            let initial_status = StandbyStatus {
                standby_id,
                db_uuid: existing_sc.as_ref().map(|s| s.db_uuid).unwrap_or([0u8; 16]),
                writer_id: existing_sc.as_ref().map(|s| s.writer_id).unwrap_or([0u8; 16]),
                writer_epoch: existing_sc.as_ref().map(|s| s.writer_epoch).unwrap_or(0),
                page_generation: existing_sc.as_ref().map(|s| s.page_generation).unwrap_or(0),
                applied_commit_seq: existing_sc.as_ref().map(|s| s.commit_seq).unwrap_or(0),
                applied_page_count: existing_sc.as_ref().map(|s| s.page_count).unwrap_or(0),
                history_entries: existing_history.len(),
                connected: false,
                batches_applied: 0,
            };

            let shared = Arc::new(StandbyShared {
                data_path: cfg.data_path.clone(),
                status: Mutex::new(initial_status),
                history: Mutex::new(existing_history),
                fatal_error: Mutex::new(None),
                reclaimer: Mutex::new(StandbyReclaimer::new()),
                read_server: Mutex::new(None),
                stop: AtomicBool::new(false),
                ready_cv: Condvar::new(),
                ready: Mutex::new(false),
            });

            // If the standby file already exists on disk, open the read-only server right away.
            if cfg.data_path.exists() {
                Self::open_or_refresh_read_server(&shared, &cfg)?;
                let mut r = shared.ready.lock().unwrap_or_else(|e| e.into_inner());
                *r = true;
                shared.ready_cv.notify_all();
            }

            let f_shared = Arc::clone(&shared);
            let f_cfg = cfg.clone();
            let follower_thread = std::thread::Builder::new()
                .name("pgarbor-standby-follower".to_string())
                .spawn(move || {
                    follower_loop(f_shared, f_cfg, primary_addr, standby_id);
                })
                .map_err(|e| PgError::new(SqlState::INTERNAL_ERROR, format!("could not spawn standby follower: {e}")))?;

            let r_shared = Arc::clone(&shared);
            let r_grace = cfg.reclaim_grace;
            let r_interval = cfg.reclaim_interval;
            let r_report_only = cfg.reclaim_report_only;
            let reclaim_thread = std::thread::Builder::new()
                .name("pgarbor-standby-reclaim".to_string())
                .spawn(move || {
                    while !r_shared.stop.load(Ordering::Acquire) {
                        std::thread::sleep(r_interval.min(Duration::from_millis(200)));
                        if r_shared.stop.load(Ordering::Acquire) {
                            break;
                        }
                        if r_shared.data_path.exists() {
                            let pinned = r_shared
                                .read_server
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .as_ref()
                                .map(StandbyReadServer::pinned_dir_root)
                                .into_iter()
                                .collect::<Vec<_>>();
                            let _ = r_shared.reclaimer.lock().unwrap_or_else(|e| e.into_inner()).run_pass(
                                &r_shared.data_path,
                                &pinned,
                                Instant::now(),
                                r_grace,
                                r_report_only,
                            );
                        }
                    }
                })
                .map_err(|e| PgError::new(SqlState::INTERNAL_ERROR, format!("could not spawn standby reclaim thread: {e}")))?;

            Ok(Self {
                shared,
                cfg,
                lock_file: Mutex::new(Some(lock_file)),
                follower_thread: Mutex::new(Some(follower_thread)),
                reclaim_thread: Mutex::new(Some(reclaim_thread)),
            })
        }

        fn open_or_refresh_read_server(shared: &Arc<StandbyShared>, cfg: &StandbyConfig) -> Result<()> {
            let open_opts = OpenOptions {
                read_only: true,
                verify: VerifyLevel::Roots,
                ..OpenOptions::default()
            };
            let db = Database::open(&shared.data_path, open_opts)?;
            let mut slot = shared.read_server.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(srv) = slot.as_ref() {
                srv.swap_db(db)?;
            } else {
                let branch = db
                    .engine()
                    .branches()
                    .default_branch()?
                    .map(|r| r.name)
                    .unwrap_or_else(|| "main".to_string());
                let mut scfg = ServerConfig::loopback(&branch).with_tcp(&cfg.read_host, cfg.read_port);
                scfg.auth = cfg.auth;
                scfg.max_connections = cfg.max_connections;
                scfg.allow_nonloopback = cfg.allow_nonloopback;
                let srv = StandbyReadServer::start(db, scfg)?;
                *slot = Some(srv);
            }
            Ok(())
        }

        /// Wait until the initial snapshot is applied (or a fatal divergence error occurs).
        pub fn wait_ready(&self, timeout: Duration) -> Result<()> {
            let deadline = Instant::now() + timeout;
            let mut ready = self.shared.ready.lock().unwrap_or_else(|e| e.into_inner());
            while !*ready {
                if let Some(err) = self.shared.fatal_error.lock().unwrap_or_else(|e| e.into_inner()).clone() {
                    return Err(err);
                }
                if self.shared.stop.load(Ordering::Acquire) {
                    return Err(PgError::new(SqlState::ADMIN_SHUTDOWN, "standby stopped before becoming ready"));
                }
                let now = Instant::now();
                if now >= deadline {
                    return Err(PgError::new(SqlState::QUERY_CANCELED, "timed out waiting for standby initial snapshot"));
                }
                let (next, _) = self
                    .shared
                    .ready_cv
                    .wait_timeout(ready, deadline - now)
                    .unwrap_or_else(|e| e.into_inner());
                ready = next;
            }
            Ok(())
        }

        /// Wait until the standby has durably applied at least `target_seq` (or failed loudly).
        pub fn wait_for_commit(&self, target_seq: u64, timeout: Duration) -> Result<StandbyStatus> {
            let deadline = Instant::now() + timeout;
            loop {
                if let Some(err) = self.fatal_error() {
                    return Err(err);
                }
                let st = self.status();
                if st.applied_commit_seq >= target_seq {
                    return Ok(st);
                }
                if Instant::now() >= deadline {
                    return Err(PgError::new(
                        SqlState::QUERY_CANCELED,
                        format!("timed out waiting for standby to apply commit {target_seq} (at {})", st.applied_commit_seq),
                    ));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        /// Run one independent reclaim pass immediately against the standby file.
        pub fn run_reclaim_pass(&self) -> Result<ReclaimReport> {
            let pinned = self
                .shared
                .read_server
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .map(StandbyReadServer::pinned_dir_root)
                .into_iter()
                .collect::<Vec<_>>();
            self.shared.reclaimer.lock().unwrap_or_else(|e| e.into_inner()).run_pass(
                &self.shared.data_path,
                &pinned,
                Instant::now(),
                self.cfg.reclaim_grace,
                self.cfg.reclaim_report_only,
            )
        }

        pub fn read_addr(&self) -> Option<SocketAddr> {
            self.shared
                .read_server
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .map(StandbyReadServer::addr)
        }

        pub fn read_url(&self, user: &str, database: &str) -> Option<String> {
            let addr = self.read_addr()?;
            let host = if addr.ip().is_unspecified() { "127.0.0.1".to_string() } else { addr.ip().to_string() };
            let host = if host.contains(':') { format!("[{host}]") } else { host };
            Some(format!("postgres://{user}@{host}:{}/{database}?sslmode=disable", addr.port()))
        }

        pub fn latest_db(&self) -> Option<Database> {
            self.shared
                .read_server
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .map(StandbyReadServer::current_db)
        }

        pub fn status(&self) -> StandbyStatus {
            self.shared.status.lock().unwrap_or_else(|e| e.into_inner()).clone()
        }

        pub fn history(&self) -> Vec<HistoryEntry> {
            self.shared.history.lock().unwrap_or_else(|e| e.into_inner()).clone()
        }

        pub fn fatal_error(&self) -> Option<PgError> {
            self.shared.fatal_error.lock().unwrap_or_else(|e| e.into_inner()).clone()
        }

        pub fn is_stopped(&self) -> bool {
            self.shared.stop.load(Ordering::Acquire)
        }

        pub fn shutdown(&self) {
            self.shared.stop.store(true, Ordering::Release);
            if let Some(h) = self.follower_thread.lock().unwrap_or_else(|e| e.into_inner()).take() {
                let _ = h.join();
            }
            if let Some(h) = self.reclaim_thread.lock().unwrap_or_else(|e| e.into_inner()).take() {
                let _ = h.join();
            }
            if let Some(srv) = self.shared.read_server.lock().unwrap_or_else(|e| e.into_inner()).take() {
                srv.shutdown();
            }
            // Drop sidecar lock last so `promote` cannot race teardown.
            let _ = self.lock_file.lock().unwrap_or_else(|e| e.into_inner()).take();
            let mut r = self.shared.ready.lock().unwrap_or_else(|e| e.into_inner());
            *r = true;
            self.shared.ready_cv.notify_all();
        }
    }

    impl Drop for StandbyNode {
        fn drop(&mut self) {
            self.shared.stop.store(true, Ordering::Release);
        }
    }

    fn set_fatal(shared: &Arc<StandbyShared>, err: PgError) {
        *shared.fatal_error.lock().unwrap_or_else(|e| e.into_inner()) = Some(err);
        shared.stop.store(true, Ordering::Release);
        let mut r = shared.ready.lock().unwrap_or_else(|e| e.into_inner());
        *r = true;
        shared.ready_cv.notify_all();
    }

    fn follower_loop(shared: Arc<StandbyShared>, cfg: StandbyConfig, primary_addr: String, standby_id: [u8; 16]) {
        while !shared.stop.load(Ordering::Acquire) {
            match run_follower_session(&shared, &cfg, &primary_addr, standby_id) {
                Ok(()) => break,
                Err(err) => {
                    // Lineage divergence, promotion fencing, corruption, or unsupported protocol fail loudly!
                    let fatal = matches!(
                        err.sqlstate.code(),
                        "55000" | "XX001" | "XX002" | "0A000" | "08P01"
                    );
                    if fatal {
                        set_fatal(&shared, err);
                        return;
                    }
                    shared.status.lock().unwrap_or_else(|e| e.into_inner()).connected = false;
                    std::thread::sleep(cfg.reconnect_interval);
                }
            }
        }
    }

    fn build_hello(data_path: &Path, standby_id: [u8; 16], allow_full_copy: bool) -> Result<HelloMsg> {
        if !data_path.exists() {
            return Ok(HelloMsg {
                protocol_version: REPL_PROTOCOL_VERSION,
                standby_id,
                has_state: false,
                db_uuid: [0u8; 16],
                writer_id: [0u8; 16],
                writer_epoch: 0,
                page_generation: 0,
                commit_seq: 0,
                page_count: 0,
                allow_full_copy,
            });
        }
        // Always derive commit_seq/page_count/db_uuid and directory lineage directly from the `.pga`
        // file so a crash between superblock fsync and sidecar rename recovers accurately.
        let db = Database::open(data_path, OpenOptions { read_only: true, verify: VerifyLevel::Roots, ..OpenOptions::default() })?;
        let id = read_identity(&db)?;
        Ok(HelloMsg {
            protocol_version: REPL_PROTOCOL_VERSION,
            standby_id,
            has_state: true,
            db_uuid: id.db_uuid,
            writer_id: id.writer_id,
            writer_epoch: id.writer_epoch,
            page_generation: id.page_generation,
            commit_seq: id.commit_seq,
            page_count: id.page_count,
            allow_full_copy,
        })
    }

    fn run_follower_session(
        shared: &Arc<StandbyShared>,
        cfg: &StandbyConfig,
        primary_addr: &str,
        standby_id: [u8; 16],
    ) -> Result<()> {
        let mut stream = TcpStream::connect(primary_addr)
            .map_err(|e| PgError::io(&format!("could not connect to primary \"{primary_addr}\""), &e))?;
        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(Some(cfg.io_timeout));
        let _ = stream.set_write_timeout(Some(cfg.io_timeout));

        stream.write_all(&REPL_MAGIC).map_err(|e| PgError::io("replication greeting write", &e))?;
        stream.flush().map_err(|e| PgError::io("replication greeting flush", &e))?;
        let mut reply_magic = [0u8; 8];
        stream.read_exact(&mut reply_magic).map_err(|e| PgError::io("replication greeting read", &e))?;
        if reply_magic != REPL_MAGIC {
            return Err(protocol_err("primary returned invalid replication magic"));
        }

        let hello = build_hello(&shared.data_path, standby_id, cfg.allow_full_copy)?;
        send_repl_frame(&mut stream, &ReplFrame::Hello(hello.clone()))?;
        stream.flush().map_err(|e| PgError::io("replication hello flush", &e))?;

        let welcome = match recv_repl_frame(&mut stream)? {
            Some(ReplFrame::Welcome(w)) => w,
            Some(ReplFrame::Error { sqlstate, message }) => {
                let code = SqlState::from_code(&sqlstate).unwrap_or(SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE);
                return Err(PgError::new(code, message));
            }
            Some(_) => return Err(protocol_err("expected Welcome frame from primary")),
            None => return Err(PgError::io("primary closed connection during handshake", &io::Error::from(io::ErrorKind::UnexpectedEof))),
        };
        if welcome.protocol_version != REPL_PROTOCOL_VERSION {
            return Err(PgError::new(
                SqlState::FEATURE_NOT_SUPPORTED,
                format!("unsupported primary replication version {}", welcome.protocol_version),
            ));
        }
        if !welcome.page_size.is_power_of_two() || !(4096..=65536).contains(&welcome.page_size) {
            return Err(PgError::corruption(format!("invalid primary page size {}", welcome.page_size)));
        }

        let mut is_full = welcome.mode == MODE_FULL;
        let (mut cur_slot, mut cur_seq, mut cur_page_count) = if !is_full && shared.data_path.exists() {
            let (slot, sb) = read_active_slot_from_file(&shared.data_path)?;
            if sb.db_uuid != welcome.db_uuid || sb.page_size != welcome.page_size {
                return Err(diverged_err("standby file identity does not match primary Welcome"));
            }
            (slot, sb.commit_seq, sb.page_count)
        } else {
            is_full = true;
            (0usize, 0u64, 0u64)
        };

        {
            let mut st = shared.status.lock().unwrap_or_else(|e| e.into_inner());
            st.connected = true;
            st.db_uuid = welcome.db_uuid;
            st.writer_id = welcome.writer_id;
            st.writer_epoch = welcome.writer_epoch;
            st.page_generation = welcome.page_generation;
        }

        let mut pending_pages: Vec<(u64, Vec<u8>)> = Vec::new();
        let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
        while !shared.stop.load(Ordering::Acquire) {
            let frame = match recv_repl_frame_poll(&mut stream) {
                Ok(Some(Some(f))) => f,
                Ok(Some(None)) => continue,
                Ok(None) => {
                    return Err(PgError::io(
                        "primary closed replication stream",
                        &io::Error::from(io::ErrorKind::UnexpectedEof),
                    ));
                }
                Err(e) => return Err(e),
            };
            match frame {
                ReplFrame::Error { sqlstate, message } => {
                    let code = SqlState::from_code(&sqlstate).unwrap_or(SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE);
                    return Err(PgError::new(code, message));
                }
                ReplFrame::PageData { page_id, raw } => {
                    verify_raw_page(welcome.page_size, page_id, &raw)?;
                    if !is_full && page_id <= cur_page_count {
                        return Err(diverged_err(format!(
                            "incremental stream attempted to overwrite existing page {page_id} (applied page_count {cur_page_count})"
                        )));
                    }
                    pending_pages.push((page_id, raw));
                }
                ReplFrame::CommitBatch(batch) => {
                    let sb = decode_raw_superblock(&batch.superblock_image)?
                        .ok_or_else(|| PgError::corruption("CommitBatch carries empty superblock"))?;
                    if sb.db_uuid != welcome.db_uuid || sb.page_size != welcome.page_size {
                        return Err(diverged_err("CommitBatch superblock identity mismatch"));
                    }
                    if sb.commit_seq != batch.commit_seq || sb.page_count != batch.page_count {
                        return Err(PgError::corruption("CommitBatch header disagrees with superblock image"));
                    }
                    if !is_full && batch.commit_seq < cur_seq {
                        return Err(diverged_err(format!(
                            "CommitBatch commit_seq {} regressed below applied {}",
                            batch.commit_seq, cur_seq
                        )));
                    }
                    if !is_full && batch.page_count < cur_page_count {
                        return Err(diverged_err(format!(
                            "CommitBatch page_count {} regressed below applied {}",
                            batch.page_count, cur_page_count
                        )));
                    }
                    // Validate history entries before applying any bytes.
                    let mut prev_hseq = 0u64;
                    for h in &batch.history_entries {
                        if h.commit_seq > batch.commit_seq || h.data_root > batch.page_count || h.directory_root > batch.page_count {
                            return Err(PgError::corruption("history entry references out-of-range commit or root"));
                        }
                        if h.extra_databases.iter().any(|&(_, r)| r > batch.page_count) {
                            return Err(PgError::corruption("history entry references out-of-range extra database root"));
                        }
                        if h.commit_seq < prev_hseq {
                            return Err(PgError::corruption("history entries out of commit order"));
                        }
                        prev_hseq = h.commit_seq;
                    }

                    // Apply atomically (serialized with reclaim so slots never race a punch pass):
                    // pages -> set_len -> sync_data -> inactive superblock slot -> sync_data.
                    let _reclaim_guard = shared.reclaimer.lock().unwrap_or_else(|e| e.into_inner());
                    let next_slot = if is_full {
                        let tmp = sibling_path(&shared.data_path, REPL_TEMP_SUFFIX);
                        let f = FsOpenOptions::new()
                            .read(true)
                            .write(true)
                            .create(true)
                            .truncate(true)
                            .open(&tmp)
                            .map_err(|e| PgError::io("standby temp file create", &e))?;
                        for (pid, raw) in pending_pages.drain(..) {
                            if pid > batch.page_count {
                                return Err(PgError::corruption("streamed page id exceeds CommitBatch page_count"));
                            }
                            write_all_at(&f, page_offset(welcome.page_size, pid)?, &raw)
                                .map_err(|e| PgError::io("standby temp page write", &e))?;
                        }
                        let target_len = file_len_for(welcome.page_size, batch.page_count)?;
                        f.set_len(target_len).map_err(|e| PgError::io("standby temp set_len", &e))?;
                        f.sync_data().map_err(|e| PgError::io("standby temp page sync", &e))?;
                        write_all_at(&f, 0, &batch.superblock_image)
                            .map_err(|e| PgError::io("standby temp superblock write", &e))?;
                        write_all_at(&f, SUPERBLOCK_SLOT_SIZE as u64, &[0u8; SUPERBLOCK_SLOT_SIZE])
                            .map_err(|e| PgError::io("standby temp slot 1 zero", &e))?;
                        f.sync_all().map_err(|e| PgError::io("standby temp sync_all", &e))?;
                        drop(f);
                        std::fs::rename(&tmp, &shared.data_path)
                            .map_err(|e| PgError::io("standby atomic rename", &e))?;
                        sync_dir(&parent_dir(&shared.data_path))
                            .map_err(|e| PgError::io("standby dir sync", &e))?;
                        is_full = false;
                        0usize
                    } else {
                        let f = FsOpenOptions::new()
                            .read(true)
                            .write(true)
                            .open(&shared.data_path)
                            .map_err(|e| PgError::io("standby open for append", &e))?;
                        for (pid, raw) in pending_pages.drain(..) {
                            if pid <= cur_page_count || pid > batch.page_count {
                                return Err(PgError::corruption("incremental page id out of allowed range"));
                            }
                            write_all_at(&f, page_offset(welcome.page_size, pid)?, &raw)
                                .map_err(|e| PgError::io("standby page write", &e))?;
                        }
                        let target_len = file_len_for(welcome.page_size, batch.page_count)?;
                        f.set_len(target_len).map_err(|e| PgError::io("standby set_len", &e))?;
                        f.sync_data().map_err(|e| PgError::io("standby page sync", &e))?;
                        let slot = 1 - cur_slot;
                        let slot_off = (slot * SUPERBLOCK_SLOT_SIZE) as u64;
                        write_all_at(&f, slot_off, &batch.superblock_image)
                            .map_err(|e| PgError::io("standby superblock write", &e))?;
                        f.sync_data().map_err(|e| PgError::io("standby superblock sync", &e))?;
                        slot
                    };

                    cur_slot = next_slot;
                    cur_seq = batch.commit_seq;
                    cur_page_count = batch.page_count;
                    drop(_reclaim_guard);

                    append_history_file(&shared.data_path, &batch.history_entries)?;
                    write_sidecar(
                        &shared.data_path,
                        &StandbySidecar {
                            standby_id,
                            db_uuid: welcome.db_uuid,
                            writer_id: batch.writer_id,
                            writer_epoch: batch.writer_epoch,
                            page_generation: batch.page_generation,
                            commit_seq: batch.commit_seq,
                            page_count: batch.page_count,
                        },
                    )?;
                    StandbyNode::open_or_refresh_read_server(shared, cfg)?;
                    {
                        let mut hist = shared.history.lock().unwrap_or_else(|e| e.into_inner());
                        hist.extend(batch.history_entries);
                        let mut st = shared.status.lock().unwrap_or_else(|e| e.into_inner());
                        st.writer_id = batch.writer_id;
                        st.writer_epoch = batch.writer_epoch;
                        st.page_generation = batch.page_generation;
                        st.applied_commit_seq = batch.commit_seq;
                        st.applied_page_count = batch.page_count;
                        st.history_entries = hist.len();
                        st.batches_applied += 1;
                    }
                    {
                        let mut ready = shared.ready.lock().unwrap_or_else(|e| e.into_inner());
                        if !*ready {
                            *ready = true;
                            shared.ready_cv.notify_all();
                        }
                    }

                    // Test hook lets synchronous-ack tests pause right before flushing the Ack frame.
                    if let Some(hook) = &cfg.before_ack {
                        hook(batch.commit_seq);
                    }
                    send_repl_frame(
                        &mut stream,
                        &ReplFrame::Ack(AckMsg {
                            commit_seq: batch.commit_seq,
                            flushed_page_count: batch.page_count,
                            writer_epoch: batch.writer_epoch,
                            standby_id,
                        }),
                    )?;
                    stream.flush().map_err(|e| PgError::io("standby ack flush", &e))?;
                }
                ReplFrame::Ping => {}
                ReplFrame::Bye => return Ok(()),
                ReplFrame::Hello(_) | ReplFrame::Ack(_) | ReplFrame::Welcome(_) => {
                    return Err(protocol_err("unexpected client frame received from primary"));
                }
            }
        }
        let _ = send_repl_frame(&mut stream, &ReplFrame::Bye);
        let _ = stream.flush();
        Ok(())
    }

    // ---- Promote standby cleanly to writable primary ----

    /// Promote a stopped standby `.pga` file into a writable primary:
    /// bumps `writer_id` to a fresh random value and increments `writer_epoch`, resets
    /// `Mwriter_history` so the stale old primary cannot silently rejoin, imports any pending
    /// history entries from `<data>.standby-history`, clears `Mstandby_mode`, and removes
    /// `<data>.standby-state` after the durable commit.
    pub fn promote_file(data_path: &Path, verify: VerifyLevel) -> Result<PromoteReport> {
        let _lock = acquire_standby_lock(data_path)?;
        let pending_history = read_history_file(data_path)?;
        let db = Database::open(
            data_path,
            OpenOptions { read_only: false, verify, ..OpenOptions::default() },
        )?;
        let report = promote_database_with_history(&db, &pending_history)?;
        db.close()?;
        let state_path = sibling_path(data_path, STANDBY_STATE_SUFFIX);
        let _ = std::fs::remove_file(state_path);
        Ok(report)
    }

    /// Promote an open writable `Database` handle by bumping `writer_id` and `writer_epoch` and
    /// fencing off the prior primary's lineage.
    pub fn promote_database(db: &Database) -> Result<PromoteReport> {
        promote_database_with_history(db, &[])
    }

    fn promote_database_with_history(db: &Database, pending_history: &[HistoryEntry]) -> Result<PromoteReport> {
        let container = db.engine().container();
        if container.is_read_only() {
            return Err(PgError::new(
                SqlState::READ_ONLY_SQL_TRANSACTION,
                "cannot promote a read-only database handle",
            ));
        }
        let mut w = container.begin_write()?;
        let base_sb = *w.base_superblock();
        let next_seq = w.commit_seq().0;
        let dir_root = w.directory_root();
        let mut t = w.tree(dir_root);
        let cur = read_identity_from_kv(&t, base_sb.db_uuid.0, base_sb.commit_seq.0, base_sb.page_count)?;
        let mut new_writer_id = random_id16();
        while new_writer_id == cur.writer_id {
            new_writer_id = random_id16();
        }
        let new_epoch = cur
            .writer_epoch
            .checked_add(1)
            .ok_or_else(|| PgError::internal("writer epoch overflow"))?;

        // Fence off the stale primary: reset lineage to only the promoted writer id.
        let new_history = vec![WriterHistoryEntry { writer_id: new_writer_id, max_commit_seq: next_seq }];
        let mut promoted_from = Vec::with_capacity(40);
        promoted_from.extend_from_slice(&cur.writer_id);
        promoted_from.extend_from_slice(&cur.writer_epoch.to_le_bytes());
        promoted_from.extend_from_slice(&base_sb.commit_seq.0.to_le_bytes());
        promoted_from.extend_from_slice(&cur.page_generation.to_le_bytes());

        t.put(META_WRITER_ID, &new_writer_id)?;
        t.put(META_WRITER_EPOCH, &new_epoch.to_le_bytes())?;
        t.put(META_PAGE_GENERATION, &cur.page_generation.to_le_bytes())?;
        t.put(META_WRITER_HISTORY, &encode_writer_history(&new_history))?;
        t.put(META_PROMOTED_FROM, &promoted_from)?;
        t.put(META_STANDBY_MODE, &[0])?;

        let mut imported = 0usize;
        for h in pending_history {
            let key = history_key(h.commit_seq);
            if t.get(&key)?.is_none() {
                t.put(&key, &encode_history_entry(h))?;
                imported += 1;
            }
        }
        let new_dir = t.root();
        drop(t);
        w.set_directory_root(new_dir);
        let committed_seq = w.commit()?;
        Ok(PromoteReport {
            old_writer_id: cur.writer_id,
            new_writer_id,
            old_writer_epoch: cur.writer_epoch,
            new_writer_epoch: new_epoch,
            page_generation: cur.page_generation,
            commit_seq: committed_seq.0,
            history_entries_imported: imported,
        })
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::client::WireClient;
        use crate::server::Server;
        use pgarbor::SessionOptions;

        fn query_rows(url_addr: SocketAddr, sql: &str) -> Result<Vec<Vec<Option<String>>>> {
            let mut client = WireClient::connect_tcp(url_addr, "postgres", "postgres", None)?;
            let resp = client.simple_query(sql)?;
            if let Some(err) = resp.error {
                let code = SqlState::from_code(err.sqlstate()).unwrap_or(SqlState::INTERNAL_ERROR);
                let _ = client.terminate();
                return Err(PgError::new(code, err.message()));
            }
            let out = resp
                .results
                .into_iter()
                .flat_map(|rs| rs.rows)
                .map(|row| {
                    row.into_iter()
                        .map(|c| c.map(|b| String::from_utf8_lossy(&b).into_owned()))
                        .collect()
                })
                .collect();
            let _ = client.terminate();
            Ok(out)
        }

        #[test]
        fn url_parser_accepts_schemes_and_rejects_bad_inputs() {
            assert_eq!(parse_primary_url("pgarbor-repl://127.0.0.1:5439").unwrap(), "127.0.0.1:5439");
            assert_eq!(parse_primary_url("postgres://user@127.0.0.1:5432/postgres").unwrap(), "127.0.0.1:5432");
            assert_eq!(parse_primary_url("[::1]:6000").unwrap(), "[::1]:6000");
            assert!(parse_primary_url("").is_err());
            assert!(parse_primary_url("http://127.0.0.1:5432").is_err());
            assert!(parse_primary_url("127.0.0.1:0").is_err());
            assert!(parse_primary_url("127.0.0.1").is_err());
        }

        #[test]
        fn primary_writes_standby_reads_reclaim_kill_restart_promote_and_fence() {
            let dir = tempfile::tempdir().expect("tempdir");
            let primary_path = dir.path().join("primary.pga");
            let standby_path = dir.path().join("standby.pga");

            let primary_db = Database::create(&primary_path, OpenOptions::default()).expect("create primary");
            let repl_srv = ReplicationServer::start(primary_db.clone(), ReplicationServerConfig::default())
                .expect("start repl");
            let repl_url = repl_srv.url();
            let stale_identity = repl_srv.identity().clone();

            // Start standby follower serving read-only SQL on an ephemeral port.
            let mut scfg = StandbyConfig::new(&repl_url, &standby_path);
            scfg.reclaim_grace = Duration::ZERO;
            scfg.reclaim_report_only = false;
            let standby = StandbyNode::start(scfg).expect("start standby");
            standby.wait_ready(Duration::from_secs(10)).expect("standby ready");

            // Write multiple commits on primary (creating overwritten unreachable pages too).
            {
                let mut s = primary_db.session("main", SessionOptions::default()).expect("primary session");
                s.simple_query("CREATE TABLE items (id int primary key, v text)").expect("create");
                for i in 1..=5 {
                    s.simple_query(&format!("INSERT INTO items VALUES ({i}, 'val-{i}')")).expect("insert");
                }
                s.simple_query("UPDATE items SET v = 'updated-1' WHERE id = 1").expect("update");
                let seq = primary_db.engine().container().commit_seq().0;
                repl_srv.notify_commit(seq);
            }

            let target_seq = primary_db.engine().container().commit_seq().0;
            let st = standby.wait_for_commit(target_seq, Duration::from_secs(10)).expect("standby caught up");
            assert_eq!(st.applied_commit_seq, target_seq);
            assert!(standby.history().iter().any(|h| h.commit_seq == target_seq));

            // Standby serves read-only queries with exact rows and refuses writes (25006).
            let read_addr = standby.read_addr().expect("read addr");
            let rows = query_rows(read_addr, "SELECT id, v FROM items ORDER BY id").expect("standby read");
            assert_eq!(
                rows,
                vec![
                    vec![Some("1".into()), Some("updated-1".into())],
                    vec![Some("2".into()), Some("val-2".into())],
                    vec![Some("3".into()), Some("val-3".into())],
                    vec![Some("4".into()), Some("val-4".into())],
                    vec![Some("5".into()), Some("val-5".into())],
                ]
            );
            let write_err = query_rows(read_addr, "INSERT INTO items VALUES (99, 'nope')").expect_err("write must fail");
            assert_eq!(write_err.sqlstate.code(), "25006");

            // Independent reclaim runs on standby without touching primary.
            let reclaim = standby.run_reclaim_pass().expect("reclaim pass");
            assert!(reclaim.reachable_pages > 0);
            assert!(reclaim.total_pages >= reclaim.reachable_pages);
            assert!(reclaim.unmarked_pages > 0);

            // Kill/drop both primary and standby, then restart both cleanly.
            standby.shutdown();
            repl_srv.shutdown().expect("stop repl");
            primary_db.close().expect("close primary");
            drop(standby);
            drop(repl_srv);
            drop(primary_db);

            let primary_db2 = Database::open(&primary_path, OpenOptions::default()).expect("reopen primary");
            let repl_srv2 = ReplicationServer::start(primary_db2.clone(), ReplicationServerConfig::default())
                .expect("restart repl");
            let mut scfg2 = StandbyConfig::new(repl_srv2.url(), &standby_path);
            scfg2.reclaim_grace = Duration::from_secs(600);
            let standby2 = StandbyNode::start(scfg2).expect("restart standby");
            standby2.wait_ready(Duration::from_secs(10)).expect("standby2 ready");
            let s2_seq = {
                let mut s = primary_db2.session("main", SessionOptions::default()).expect("s2");
                s.simple_query("INSERT INTO items VALUES (6, 'after-restart')").expect("insert 6");
                let seq = primary_db2.engine().container().commit_seq().0;
                repl_srv2.notify_commit(seq);
                seq
            };
            standby2.wait_for_commit(s2_seq, Duration::from_secs(10)).expect("standby2 caught up");
            let rows2 = query_rows(standby2.read_addr().expect("addr2"), "SELECT count(*) FROM items").expect("count");
            assert_eq!(rows2, vec![vec![Some("6".into())]]);

            // Stop standby and promote it to writable primary.
            standby2.shutdown();
            drop(standby2);
            let promoted = promote_file(&standby_path, VerifyLevel::Roots).expect("promote");
            assert_ne!(promoted.new_writer_id, promoted.old_writer_id);
            assert_eq!(promoted.new_writer_epoch, promoted.old_writer_epoch + 1);
            assert!(promoted.history_entries_imported > 0);

            // Promoted node accepts new writes and serves them over SQL.
            let promoted_db = Database::open(&standby_path, OpenOptions::default()).expect("open promoted");
            let promoted_srv = Server::start_with_replication(
                promoted_db.clone(),
                ServerConfig::loopback("main"),
                ReplicationServerConfig::default(),
            )
            .expect("start promoted server");
            let promoted_rows = query_rows(
                promoted_srv.tcp_addr().expect("promoted tcp"),
                "INSERT INTO items VALUES (7, 'promoted'); SELECT v FROM items WHERE id = 7",
            )
            .expect("promoted write+read");
            assert_eq!(promoted_rows, vec![vec![Some("promoted".into())]]);

            // Stale old primary identity is fenced off and fails loudly!
            let promoted_id = read_identity(&promoted_db).expect("promoted identity");
            let fence_err = validate_stale_primary_rejoin(&promoted_id, &stale_identity)
                .expect_err("stale primary must be rejected");
            assert_eq!(fence_err.sqlstate.code(), "55000");

            // Diverged standby pointing at the promoted primary also fails loudly.
            let diverged_path = dir.path().join("diverged.pga");
            let div_db = Database::create(&diverged_path, OpenOptions::default()).expect("create diverged");
            init_primary_identity(&div_db).expect("init diverged");
            div_db.close().expect("close diverged");
            drop(div_db);
            let div_standby = StandbyNode::start(StandbyConfig::new(
                promoted_srv.replication_url().expect("repl url"),
                &diverged_path,
            ))
            .expect("start diverged standby");
            let mut got_err = None;
            for _ in 0..100 {
                if let Some(e) = div_standby.fatal_error() {
                    got_err = Some(e);
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            div_standby.shutdown();
            let err = got_err.expect("diverged standby must fail loudly");
            assert_eq!(err.sqlstate.code(), "55000");

            promoted_srv.shutdown().expect("stop promoted");
            promoted_db.close().expect("close promoted");
            repl_srv2.shutdown().expect("stop repl2");
            primary_db2.close().expect("close primary2");
        }

        #[test]
        fn synchronous_ack_waits_without_holding_writer_mutex() {
            let dir = tempfile::tempdir().expect("tempdir");
            let primary_path = dir.path().join("sync_primary.pga");
            let standby_path = dir.path().join("sync_standby.pga");

            let primary_db = Database::create(&primary_path, OpenOptions::default()).expect("create");
            {
                let mut s = primary_db.session("main", SessionOptions::default()).expect("s");
                s.simple_query("CREATE TABLE sync_t (id int primary key, v text)").expect("create t");
            }
            let rcfg = ReplicationServerConfig {
                sync_mode: SyncReplMode::Sync { min_standbys: 1, timeout: Duration::from_secs(5) },
                ..ReplicationServerConfig::default()
            };
            let repl_srv = ReplicationServer::start(primary_db.clone(), rcfg).expect("start repl");

            // Gate pauses the standby's Ack for the first post-create write.
            let paused = Arc::new(AtomicBool::new(true));
            let reached_hook = Arc::new(AtomicBool::new(false));
            let p_flag = Arc::clone(&paused);
            let r_flag = Arc::clone(&reached_hook);
            let mut scfg = StandbyConfig::new(repl_srv.url(), &standby_path);
            let initial_seq = primary_db.engine().container().commit_seq().0;
            scfg.before_ack = Some(Arc::new(move |seq| {
                if seq > initial_seq && p_flag.load(Ordering::Acquire) {
                    r_flag.store(true, Ordering::Release);
                    while p_flag.load(Ordering::Acquire) {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
            }));
            let standby = StandbyNode::start(scfg).expect("start standby");
            standby.wait_ready(Duration::from_secs(10)).expect("standby ready");

            // Writer A commits locally (releases writer mutex) and waits for sync standby ack.
            let seq_a = {
                let mut s = primary_db.session("main", SessionOptions::default()).expect("s_a");
                s.simple_query("INSERT INTO sync_t VALUES (1, 'a')").expect("insert a");
                let seq = primary_db.engine().container().commit_seq().0;
                repl_srv.notify_commit(seq);
                seq
            };
            let hub = repl_srv.hub();
            let mode = SyncReplMode::Sync { min_standbys: 1, timeout: Duration::from_secs(5) };
            let waiter_a = std::thread::spawn(move || hub.wait_for_sync_ack(seq_a, &mode));

            for _ in 0..100 {
                if reached_hook.load(Ordering::Acquire) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(reached_hook.load(Ordering::Acquire), "standby did not reach before_ack gate for {seq_a}");

            // Writer B MUST be able to acquire the primary's writer mutex and commit while A waits!
            let seq_b = {
                let mut s = primary_db.session("main", SessionOptions::default()).expect("s_b");
                s.simple_query("INSERT INTO sync_t VALUES (2, 'b')").expect("insert b");
                let seq = primary_db.engine().container().commit_seq().0;
                repl_srv.notify_commit(seq);
                seq
            };
            assert!(seq_b > seq_a);
            assert!(!waiter_a.is_finished(), "writer A must still be blocked awaiting standby ack");

            // Release the gate; standby sends Ack and writer A completes with durable ack!
            paused.store(false, Ordering::Release);
            let ack = waiter_a.join().expect("join A").expect("sync ack ok");
            assert_eq!(ack.commit_seq, seq_a);
            assert!(ack.acked_standbys >= 1);

            standby.wait_for_commit(seq_b, Duration::from_secs(10)).expect("standby applied B");
            standby.shutdown();
            repl_srv.shutdown().expect("stop repl");
            primary_db.close().expect("close primary");
        }

        #[test]
        fn page_generation_mismatch_is_rejected_loudly() {
            let dir = tempfile::tempdir().expect("tempdir");
            let primary_path = dir.path().join("gen_primary.pga");
            let standby_path = dir.path().join("gen_standby.pga");

            let primary_db = Database::create(&primary_path, OpenOptions::default()).expect("create");
            let repl_srv = ReplicationServer::start(primary_db.clone(), ReplicationServerConfig::default())
                .expect("start repl");
            let standby = StandbyNode::start(StandbyConfig::new(repl_srv.url(), &standby_path))
                .expect("start standby");
            standby.wait_ready(Duration::from_secs(10)).expect("ready");
            standby.shutdown();
            drop(standby);

            // Simulate compaction bumping page_generation on primary.
            let page_gen = bump_page_generation(&primary_db).expect("bump page gen");
            assert_eq!(page_gen, 1);

            let standby2 = StandbyNode::start(StandbyConfig::new(repl_srv.url(), &standby_path))
                .expect("restart standby");
            let mut got_err = None;
            for _ in 0..100 {
                if let Some(e) = standby2.fatal_error() {
                    got_err = Some(e);
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            standby2.shutdown();
            let err = got_err.expect("page generation mismatch must fail loudly");
            assert_eq!(err.sqlstate.code(), "55000");
            assert!(err.message.contains("page generation"), "unexpected message: {}", err.message);

            repl_srv.shutdown().expect("stop repl");
            primary_db.close().expect("close primary");
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub use imp::{
    bump_page_generation, init_primary_identity, promote_database, promote_file, read_identity,
    record_history_entry, validate_follower_lineage, validate_stale_primary_rejoin, HelloMsg,
    ReplicationServer, StandbyNode, SyncAckHub,
};
