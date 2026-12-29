//! Sequential CRC32C-framed micro-WAL sidecar (`PGAWAL01`, amendment `storage-micro-wal`).
//!
//! Each committed page delta is encoded into one contiguous frame and written with **1 sequential
//! `write_all_at` + 1 `sync_data()`** under [`SyncMode::Full`] (vs 2 flushes in CoW superblock
//! commits). Committed frames recover cleanly across torn/corrupt tails via [`read_valid_frames`]
//! and fold back into a [`Container`] via [`MicroWal::checkpoint_into`].
//! Zero `unsafe` code, zero new dependencies, `wasm32-unknown-unknown` clean.

use crate::container::handle::{ContainerInner, ContainerState};
use crate::container::write::WriteTxn;
use crate::container::{Container, SyncMode};
use crate::error;
use crate::format::consts::{is_valid_page_size, payload_capacity, FEATURE_ENCRYPTED_PAGES, FEATURE_REQUIRED_MASK, KNOWN_FEATURES, PAGE_HEADER_LEN, PAGE_MAGIC};
use crate::format::page::{decode_page, page_checksum, PageRef};
use crate::format::superblock::Superblock;
use crate::io::{parent_dir, sibling_path, FileIo, OpenMode, Vfs};
use pgarbor_common::{CommitSeq, DatabaseUuid, PageId, PgError, Result};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;

/// Header fields and constants for `PGAWAL01`.
pub const WAL_MAGIC: [u8; 8] = *b"PGAWAL01";
pub const WAL_HEADER_LEN: usize = 52;
pub const WAL_FRAME_MAGIC: [u8; 4] = *b"PGWF";
pub const WAL_FRAME_HEADER_LEN: usize = 48;
pub const WAL_FRAME_CRC_LEN: usize = 4;
pub const WAL_SUFFIX: &str = ".wal";
pub const MAX_WAL_FRAME_BYTES: u64 = 64 * 1024 * 1024;
/// Wake the background checkpointer once the micro-WAL reaches 16 MiB.
pub const WAL_CHECKPOINT_BYTES: u64 = 16 * 1024 * 1024;
/// Maximum WAL offset eligible for fast-path appends before falling back to CoW + reset.
pub const WAL_MAX_BYTES: u64 = 64 * 1024 * 1024;
const ENTRY_ID_LEN: usize = 8;

/// Default micro-WAL sidecar path for a container file (`<path>.wal`).
pub fn wal_path_for(path: &Path) -> PathBuf { sibling_path(path, WAL_SUFFIX) }
/// Temporary path used for atomic micro-WAL header resets (`<path>.wal.tmp`).
pub fn wal_tmp_path_for(path: &Path) -> PathBuf { sibling_path(&wal_path_for(path), ".tmp") }

/// Encoded byte length of a WAL frame carrying `dirty_pages` entries of `page_size` bytes.
pub fn frame_len_for(page_size: u32, dirty_pages: usize) -> Option<u64> {
    let entry_size = (ENTRY_ID_LEN as u64).checked_add(u64::from(page_size))?;
    let payload_len = (dirty_pages as u64).checked_mul(entry_size)?;
    (WAL_FRAME_HEADER_LEN as u64).checked_add(payload_len)?.checked_add(WAL_FRAME_CRC_LEN as u64)
}

/// Validated identity header stored at offset `0..WAL_HEADER_LEN`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WalHeader {
    pub db_uuid: DatabaseUuid,
    pub page_size: u32,
    pub base_commit_seq: CommitSeq,
    pub base_page_generation: u64,
}

impl WalHeader {
    /// Encode the 52-byte little-endian header with trailing CRC32C over bytes `0..48`.
    pub fn encode(&self) -> Result<[u8; WAL_HEADER_LEN]> {
        if !is_valid_page_size(self.page_size) { return Err(PgError::internal(format!("invalid WAL page size {}", self.page_size))); }
        if self.base_commit_seq.0 == 0 { return Err(PgError::internal("invalid WAL base_commit_seq 0")); }
        let mut out = [0u8; WAL_HEADER_LEN];
        out[0..8].copy_from_slice(&WAL_MAGIC);
        out[8..24].copy_from_slice(&self.db_uuid.0);
        out[24..28].copy_from_slice(&self.page_size.to_le_bytes());
        out[32..40].copy_from_slice(&self.base_commit_seq.0.to_le_bytes());
        out[40..48].copy_from_slice(&self.base_page_generation.to_le_bytes());
        let crc = crc32c::crc32c(&out[0..48]); out[48..52].copy_from_slice(&crc.to_le_bytes());
        Ok(out)
    }

    /// Decode and CRC32C-verify a 52-byte WAL header.
    pub fn decode(bytes: &[u8]) -> Result<WalHeader> {
        let b = bytes.get(..WAL_HEADER_LEN).ok_or_else(|| {
            error::corrupt(format!("micro-WAL header truncated: {} of {WAL_HEADER_LEN} bytes", bytes.len()))
        })?;
        if b[0..8] != WAL_MAGIC { return Err(error::corrupt("micro-WAL header has bad magic")); }
        let (stored, computed) = (read_u32(b, 48)?, crc32c::crc32c(&b[0..48]));
        if stored != computed { return Err(error::corrupt(format!("micro-WAL header CRC32C mismatch: stored 0x{stored:08x}, computed 0x{computed:08x}"))); }
        let page_size = read_u32(b, 24)?;
        if !is_valid_page_size(page_size) { return Err(error::corrupt(format!("micro-WAL header has invalid page size {page_size}"))); }
        if read_u32(b, 28)? != 0 { return Err(error::corrupt("micro-WAL header reserved field is nonzero")); }
        let base_commit_seq = read_u64(b, 32)?;
        if base_commit_seq == 0 { return Err(error::corrupt("micro-WAL header has invalid base_commit_seq 0")); }
        let mut uuid = [0u8; 16];
        uuid.copy_from_slice(&b[8..24]);
        Ok(WalHeader {
            db_uuid: DatabaseUuid(uuid),
            page_size,
            base_commit_seq: CommitSeq(base_commit_seq),
            base_page_generation: read_u64(b, 40)?,
        })
    }

    /// Validate database identity, page size, page generation, and base commit ordering.
    pub fn validate_against(&self, sb: &Superblock, expected_page_generation: u64) -> Result<()> {
        if self.db_uuid != sb.db_uuid { return Err(error::corrupt("micro-WAL db_uuid does not match container superblock")); }
        if self.page_size != sb.page_size { return Err(error::corrupt(format!("micro-WAL page_size {} does not match container page_size {}", self.page_size, sb.page_size))); }
        if self.base_page_generation != expected_page_generation { return Err(error::corrupt(format!("micro-WAL page_generation {} does not match container generation {expected_page_generation}", self.base_page_generation))); }
        if self.base_commit_seq > sb.commit_seq { return Err(error::corrupt(format!("micro-WAL base_commit_seq {} is ahead of container commit_seq {}", self.base_commit_seq.0, sb.commit_seq.0))); }
        Ok(())
    }
}

/// One atomic commit record stored as a single framed write in the micro-WAL.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WalCommitFrame {
    pub commit_seq: CommitSeq,
    pub directory_root: PageId,
    pub page_count: u64,
    pub feature_flags: u64,
    pub pages: Vec<(PageId, Vec<u8>)>,
}

impl WalCommitFrame {
    /// Validate invariants and encode into a single contiguous frame buffer with trailing CRC32C.
    pub fn encode(&self, page_size: u32) -> Result<Vec<u8>> {
        if !is_valid_page_size(page_size) {
            return Err(PgError::internal(format!("invalid WAL page size {page_size}")));
        }
        validate_frame_meta(self.commit_seq, self.directory_root, self.page_count, self.feature_flags)?;
        let entry_count = u32::try_from(self.pages.len())
            .map_err(|_| PgError::internal("WAL frame has more than u32::MAX pages"))?;
        let ps = page_size as usize;
        let entry_size = ENTRY_ID_LEN.checked_add(ps).ok_or_else(|| PgError::internal("WAL entry overflow"))?;
        let payload_len = (entry_count as u64)
            .checked_mul(entry_size as u64)
            .ok_or_else(|| PgError::internal("WAL frame payload length overflow"))?;
        let total_u64 = (WAL_FRAME_HEADER_LEN as u64)
            .checked_add(payload_len)
            .and_then(|n| n.checked_add(WAL_FRAME_CRC_LEN as u64))
            .ok_or_else(|| PgError::internal("WAL frame size overflow"))?;
        if total_u64 > MAX_WAL_FRAME_BYTES {
            return Err(PgError::internal(format!(
                "WAL frame size {total_u64} exceeds MAX_WAL_FRAME_BYTES ({MAX_WAL_FRAME_BYTES})"
            )));
        }
        let total_len = usize::try_from(total_u64).map_err(|_| PgError::internal("WAL frame too large"))?;
        let mut seen = BTreeSet::new();
        for (id, bytes) in &self.pages {
            if id.is_none() || id.0 > self.page_count {
                return Err(PgError::internal(format!("WAL page id {} out of 1..={}", id.0, self.page_count)));
            }
            if !seen.insert(*id) {
                return Err(PgError::internal(format!("WAL frame contains duplicate page id {}", id.0)));
            }
            if bytes.len() != ps {
                return Err(PgError::internal(format!("WAL page {} is {} bytes, expected {ps}", id.0, bytes.len())));
            }
        }
        let mut buf = Vec::with_capacity(total_len);
        buf.extend_from_slice(&WAL_FRAME_MAGIC); buf.extend_from_slice(&entry_count.to_le_bytes());
        buf.extend_from_slice(&self.commit_seq.0.to_le_bytes()); buf.extend_from_slice(&self.directory_root.0.to_le_bytes());
        buf.extend_from_slice(&self.page_count.to_le_bytes()); buf.extend_from_slice(&self.feature_flags.to_le_bytes());
        buf.extend_from_slice(&payload_len.to_le_bytes());
        for (id, bytes) in &self.pages { buf.extend_from_slice(&id.0.to_le_bytes()); buf.extend_from_slice(bytes); }
        let crc = crc32c::crc32c(&buf); buf.extend_from_slice(&crc.to_le_bytes());
        Ok(buf)
    }
}

/// Ring metadata reported for `PGAWAL02` micro-WAL sidecars.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WalRingMeta {
    pub format: &'static str,
    pub wal_epoch: u64,
    pub ring_capacity: u64,
    pub head_offset: u64,
}

/// Outcome of scanning and validating a micro-WAL file against a container superblock.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WalRecoveryReport {
    pub header: WalHeader,
    /// Valid un-checkpointed commit frames (`commit_seq > expected_sb.commit_seq`).
    pub frames: Vec<WalCommitFrame>,
    /// Byte offset immediately after the last valid frame (or `WAL_HEADER_LEN` if none).
    pub valid_bytes: u64,
    /// Physical byte length observed when scanning.
    pub file_bytes: u64,
    /// True if a torn, corrupt, or non-monotonic tail frame was ignored.
    pub truncated_tail: bool,
    /// Human-readable reason when recovery stopped before EOF.
    pub stop_reason: Option<String>,
    /// Ring-buffer metadata when the sidecar is `PGAWAL02`; `None` for `PGAWAL01`.
    pub ring_meta: Option<WalRingMeta>,
}

/// Append-only sequential micro-WAL handle.
pub struct MicroWal {
    vfs: Arc<dyn Vfs>,
    file: Option<Box<dyn FileIo>>,
    path: PathBuf,
    header: WalHeader,
    write_offset: u64,
    last_commit_seq: CommitSeq,
    sync: SyncMode,
    frames_written: u64,
    poisoned: Option<String>,
    scratch: Vec<u8>,
}

impl MicroWal {
    fn check_healthy(&self) -> Result<()> {
        if let Some(reason) = &self.poisoned {
            return Err(PgError::internal(format!("micro-WAL \"{}\" is poisoned: {reason}", self.path.display())));
        }
        Ok(())
    }

    fn file_ref(&self) -> Result<&dyn FileIo> {
        self.file.as_deref().ok_or_else(|| PgError::internal(format!("micro-WAL \"{}\" handle is closed", self.path.display())))
    }

    fn reject_encrypted(vfs: &dyn Vfs, feature_flags: u64) -> Result<()> {
        if vfs.is_encrypted() || (feature_flags & FEATURE_ENCRYPTED_PAGES) != 0 {
            return Err(wal_enc_error());
        }
        Ok(())
    }

    /// Create or replace a micro-WAL file atomically via `<path>.tmp`, `sync_data`, `rename`,
    /// and `sync_dir`, then reopen read-write.
    pub fn create(vfs: Arc<dyn Vfs>, path: &Path, header: WalHeader, sync: SyncMode) -> Result<MicroWal> {
        Self::reject_encrypted(vfs.as_ref(), 0)?;
        let encoded = header.encode()?;
        let tmp_path = sibling_path(path, ".tmp");
        if vfs.exists(&tmp_path).unwrap_or(false) {
            let _ = vfs.remove_file(&tmp_path);
        }
        let tmp = vfs.open(&tmp_path, OpenMode::CreateTruncate)
            .map_err(|e| error::open_failed(&tmp_path, &e))?;
        let prep = (|| -> Result<()> {
            tmp.write_all_at(0, &encoded).map_err(|e| error::write_failed(&tmp_path, &e))?;
            if sync == SyncMode::Full {
                sync_wal_file(tmp.as_ref(), &tmp_path)?;
            }
            Ok(())
        })();
        drop(tmp);
        if let Err(e) = prep {
            let _ = vfs.remove_file(&tmp_path);
            return Err(e);
        }
        if let Err(e) = vfs.rename(&tmp_path, path) {
            let _ = vfs.remove_file(&tmp_path);
            return Err(error::rename_failed(&tmp_path, path, &e));
        }
        if sync == SyncMode::Full {
            let dir = parent_dir(path);
            vfs.sync_dir(&dir).map_err(|e| error::fsync_failed(&dir, &e))?;
        }
        let file = vfs.open(path, OpenMode::ReadWrite).map_err(|e| error::open_failed(path, &e))?;
        Ok(MicroWal {
            vfs, file: Some(file), path: path.to_path_buf(), header,
            write_offset: WAL_HEADER_LEN as u64, last_commit_seq: header.base_commit_seq,
            sync, frames_written: 0, poisoned: None, scratch: Vec::new(),
        })
    }

    /// Open an existing micro-WAL file, validate against `(expected_sb, expected_page_generation)`,
    /// recover valid monotonic frames, clean up any stale `.tmp`, and truncate any torn/corrupt tail.
    pub fn open(
        vfs: Arc<dyn Vfs>, path: &Path, expected_sb: &Superblock, expected_page_generation: u64, sync: SyncMode,
    ) -> Result<(MicroWal, WalRecoveryReport)> {
        Self::reject_encrypted(vfs.as_ref(), expected_sb.feature_flags)?;
        let tmp = sibling_path(path, ".tmp");
        if vfs.exists(&tmp).unwrap_or(false) { let _ = vfs.remove_file(&tmp); }
        let file = vfs.open(path, OpenMode::ReadWrite).map_err(|e| error::open_failed(path, &e))?;
        let report = read_valid_frames(file.as_ref(), path, expected_sb, expected_page_generation)?;
        if report.truncated_tail && report.valid_bytes < report.file_bytes {
            file.set_len(report.valid_bytes).map_err(|e| error::write_failed(path, &e))?;
            if sync == SyncMode::Full { sync_wal_file(file.as_ref(), path)?; }
        }
        let last_commit_seq = report.frames.last().map_or(expected_sb.commit_seq, |f| f.commit_seq);
        let wal = MicroWal {
            vfs, file: Some(file), path: path.to_path_buf(), header: report.header,
            write_offset: report.valid_bytes, last_commit_seq, sync,
            frames_written: report.frames.len() as u64, poisoned: None, scratch: Vec::new(),
        };
        Ok((wal, report))
    }

    pub fn header(&self) -> WalHeader { self.header }
    pub fn last_commit_seq(&self) -> CommitSeq { self.last_commit_seq }
    pub fn write_offset(&self) -> u64 { self.write_offset }
    pub fn frames_written(&self) -> u64 { self.frames_written }
    pub fn path(&self) -> &Path { &self.path }
    pub fn is_poisoned(&self) -> bool { self.poisoned.is_some() }

    /// Append one commit frame in **1 sequential `write_all_at` + 1 `sync_data()`** (`SyncMode::Full`).
    pub fn append_commit(&mut self, frame: &WalCommitFrame) -> Result<u64> {
        self.check_healthy()?;
        if frame.commit_seq <= self.last_commit_seq {
            return Err(PgError::internal(format!(
                "WAL commit_seq {} must be strictly greater than {}", frame.commit_seq.0, self.last_commit_seq.0
            )));
        }
        let encoded = frame.encode(self.header.page_size)?;
        let next_offset = self.write_offset.checked_add(encoded.len() as u64)
            .ok_or_else(|| PgError::internal("WAL file offset overflow"))?;
        let file = self.file_ref()?;
        file.write_all_at(self.write_offset, &encoded).map_err(|e| error::write_failed(&self.path, &e))?;
        if self.sync == SyncMode::Full
            && let Err(e) = sync_wal_file(file, &self.path)
        {
            self.poisoned = Some(format!("sync after WAL append failed: {}", e.message));
            return Err(e);
        }
        self.write_offset = next_offset;
        self.last_commit_seq = frame.commit_seq;
        self.frames_written = self.frames_written.saturating_add(1);
        Ok(next_offset)
    }

    /// Encode and append dirty pages directly into one reusable contiguous buffer (zero per-page
    /// `Vec<u8>` allocations) with **1 sequential `write_all_at` + 1 `sync_data()`**.
    pub fn append_dirty_pages<S: std::hash::BuildHasher>(
        &mut self, commit_seq: CommitSeq, directory_root: PageId, page_count: u64,
        feature_flags: u64, dirty: &HashMap<u64, PageRef, S>,
    ) -> Result<u64> {
        self.check_healthy()?;
        if commit_seq <= self.last_commit_seq {
            return Err(PgError::internal(format!(
                "WAL commit_seq {} must be strictly greater than {}", commit_seq.0, self.last_commit_seq.0
            )));
        }
        validate_frame_meta(commit_seq, directory_root, page_count, feature_flags)?;
        let ps_u32 = self.header.page_size;
        let ps = ps_u32 as usize;
        let cap = payload_capacity(ps_u32);
        let entry_count = u32::try_from(dirty.len()).map_err(|_| PgError::internal("WAL frame has more than u32::MAX pages"))?;
        let total_u64 = frame_len_for(ps_u32, dirty.len()).ok_or_else(|| PgError::internal("WAL frame size overflow"))?;
        if total_u64 > MAX_WAL_FRAME_BYTES {
            return Err(PgError::internal(format!("WAL frame size {total_u64} exceeds MAX_WAL_FRAME_BYTES ({MAX_WAL_FRAME_BYTES})")));
        }
        let total_len = usize::try_from(total_u64).map_err(|_| PgError::internal("WAL frame too large"))?;
        let payload_len = (entry_count as u64) * (ENTRY_ID_LEN as u64 + u64::from(ps_u32));
        for (&id, page) in dirty {
            if id == 0 || id > page_count || page.id.0 != id {
                return Err(PgError::internal(format!("WAL page id {id} invalid or out of 1..={page_count}")));
            }
            if page.payload.len() > cap {
                return Err(PgError::internal(format!("payload length {} exceeds page capacity {cap}", page.payload.len())));
            }
        }
        let next_offset = self.write_offset.checked_add(total_u64).ok_or_else(|| PgError::internal("WAL file offset overflow"))?;
        let buf = &mut self.scratch;
        buf.clear(); buf.resize(total_len, 0);
        buf[0..4].copy_from_slice(&WAL_FRAME_MAGIC); buf[4..8].copy_from_slice(&entry_count.to_le_bytes());
        buf[8..16].copy_from_slice(&commit_seq.0.to_le_bytes()); buf[16..24].copy_from_slice(&directory_root.0.to_le_bytes());
        buf[24..32].copy_from_slice(&page_count.to_le_bytes()); buf[32..40].copy_from_slice(&feature_flags.to_le_bytes());
        buf[40..48].copy_from_slice(&payload_len.to_le_bytes());
        let mut pos = WAL_FRAME_HEADER_LEN;
        for (&id, page) in dirty {
            buf[pos..pos + ENTRY_ID_LEN].copy_from_slice(&id.to_le_bytes());
            let slot = &mut buf[pos + ENTRY_ID_LEN..pos + ENTRY_ID_LEN + ps];
            let mut hdr = [0u8; PAGE_HEADER_LEN];
            hdr[0..4].copy_from_slice(&PAGE_MAGIC.to_le_bytes()); hdr[4] = page.kind.as_u8();
            hdr[8..16].copy_from_slice(&page.id.0.to_le_bytes()); hdr[16..24].copy_from_slice(&page.commit_seq.0.to_le_bytes());
            hdr[28..32].copy_from_slice(&(page.payload.len() as u32).to_le_bytes());
            let p_crc = page_checksum(&hdr, &page.payload); hdr[24..28].copy_from_slice(&p_crc.to_le_bytes());
            slot[..PAGE_HEADER_LEN].copy_from_slice(&hdr);
            slot[PAGE_HEADER_LEN..PAGE_HEADER_LEN + page.payload.len()].copy_from_slice(&page.payload);
            pos += ENTRY_ID_LEN + ps;
        }
        let f_crc = crc32c::crc32c(&buf[..pos]); buf[pos..pos + WAL_FRAME_CRC_LEN].copy_from_slice(&f_crc.to_le_bytes());
        let file = self.file.as_deref().ok_or_else(|| PgError::internal(format!("micro-WAL \"{}\" handle is closed", self.path.display())))?;
        file.write_all_at(self.write_offset, &buf[..total_len]).map_err(|e| error::write_failed(&self.path, &e))?;
        if self.sync == SyncMode::Full
            && let Err(e) = sync_wal_file(file, &self.path)
        {
            self.poisoned = Some(format!("sync after WAL append failed: {}", e.message));
            return Err(e);
        }
        self.write_offset = next_offset;
        self.last_commit_seq = commit_seq;
        self.frames_written = self.frames_written.saturating_add(1);
        Ok(next_offset)
    }

    /// Atomically rewrite the WAL header via `<path>.tmp`, `sync_data`, `rename`, and `sync_dir`
    /// so a crash between truncate and write cannot brick reopen. Drops handles before `rename`.
    pub fn reset(&mut self, base_commit_seq: CommitSeq, base_page_generation: u64) -> Result<()> {
        self.check_healthy()?;
        let new_header = WalHeader {
            db_uuid: self.header.db_uuid, page_size: self.header.page_size,
            base_commit_seq, base_page_generation,
        };
        let encoded = new_header.encode()?;
        let tmp_path = sibling_path(&self.path, ".tmp");
        let tmp = self.vfs.open(&tmp_path, OpenMode::CreateTruncate)
            .map_err(|e| error::open_failed(&tmp_path, &e))?;
        let prep = (|| -> Result<()> {
            tmp.write_all_at(0, &encoded).map_err(|e| error::write_failed(&tmp_path, &e))?;
            if self.sync == SyncMode::Full { sync_wal_file(tmp.as_ref(), &tmp_path)?; }
            Ok(())
        })();
        drop(tmp);
        if let Err(e) = prep {
            let _ = self.vfs.remove_file(&tmp_path);
            return Err(e);
        }
        drop(self.file.take());
        if let Err(e) = self.vfs.rename(&tmp_path, &self.path) {
            let _ = self.vfs.remove_file(&tmp_path);
            match self.vfs.open(&self.path, OpenMode::ReadWrite) {
                Ok(orig) => self.file = Some(orig),
                Err(re) => self.poisoned = Some(format!("reopen after failed WAL reset failed: {re}")),
            }
            return Err(error::rename_failed(&tmp_path, &self.path, &e));
        }
        let reopened = match self.vfs.open(&self.path, OpenMode::ReadWrite) {
            Ok(f) => f,
            Err(e) => {
                let err = error::open_failed(&self.path, &e);
                self.poisoned = Some(format!("reopen after WAL reset failed: {}", err.message));
                return Err(err);
            }
        };
        self.file = Some(reopened);
        self.header = new_header;
        self.write_offset = WAL_HEADER_LEN as u64;
        self.last_commit_seq = base_commit_seq;
        self.frames_written = 0;
        if self.sync == SyncMode::Full {
            let dir = parent_dir(&self.path);
            if let Err(e) = self.vfs.sync_dir(&dir) {
                let err = error::fsync_failed(&dir, &e);
                self.poisoned = Some(format!("sync_dir after WAL reset failed: {}", err.message));
                return Err(err);
            }
        }
        Ok(())
    }

    /// Fold all valid un-checkpointed frames into `container` as one CoW superblock transition,
    /// then reset/truncate the WAL. Returns `Ok(Some(new_seq))` if any frame was applied.
    pub fn checkpoint_into(&mut self, container: &Container, page_generation: u64) -> Result<Option<CommitSeq>> {
        self.check_healthy()?;
        container.inner.check_writable()?;
        let _writer = container.inner.writer.lock().unwrap_or_else(|e| e.into_inner());
        let _slot_sync = container.inner.slot_sync.lock().unwrap_or_else(|e| e.into_inner());
        container.inner.check_writable()?;

        let st = container.inner.current();
        let sb = st.sb;
        Self::reject_encrypted(container.vfs().as_ref(), sb.feature_flags)?;
        let report = read_valid_frames(self.file_ref()?, &self.path, &sb, page_generation)?;
        let Some(last) = report.frames.last() else {
            if report.truncated_tail || report.header.base_commit_seq != sb.commit_seq
                || report.file_bytes > WAL_HEADER_LEN as u64
            {
                self.reset(sb.commit_seq, page_generation)?;
            }
            return Ok(None);
        };
        let mut folded: BTreeMap<PageId, Vec<u8>> = BTreeMap::new();
        let mut merged_features = sb.feature_flags;
        let mut prev_page_count = sb.page_count;
        for frame in &report.frames {
            if frame.page_count < prev_page_count {
                return Err(error::corrupt(format!(
                    "WAL frame commit_seq {} shrinks page_count from {prev_page_count} to {}",
                    frame.commit_seq.0, frame.page_count
                )));
            }
            prev_page_count = frame.page_count;
            merged_features |= frame.feature_flags;
            for (id, bytes) in &frame.pages {
                if id.0 <= sb.page_count {
                    return Err(error::corrupt(format!(
                        "WAL frame commit_seq {} overwrites existing page id {} (base page_count {})",
                        frame.commit_seq.0, id.0, sb.page_count
                    )));
                }
                if folded.contains_key(id) {
                    return Err(error::corrupt(format!(
                        "WAL frame commit_seq {} duplicates page id {} from an earlier WAL frame",
                        frame.commit_seq.0, id.0
                    )));
                }
                folded.insert(*id, bytes.clone());
            }
        }
        if last.page_count < sb.page_count {
            return Err(error::corrupt(format!(
                "WAL checkpoint shrinks page_count from {} to {}", sb.page_count, last.page_count
            )));
        }
        if last.directory_root.is_none()
            || last.directory_root.0 > last.page_count
            || (last.directory_root.0 > sb.page_count && !folded.contains_key(&last.directory_root))
        {
            return Err(error::corrupt(format!(
                "WAL checkpoint directory_root {} is missing or out of range (base page_count {}, target page_count {})",
                last.directory_root.0, sb.page_count, last.page_count
            )));
        }
        if (folded.is_empty() && last.page_count != sb.page_count)
            || (last.page_count > sb.page_count && !folded.contains_key(&PageId(last.page_count)))
        {
            return Err(error::corrupt(format!(
                "WAL checkpoint page_count {} is missing trailing page (base page_count {})",
                last.page_count, sb.page_count
            )));
        }
        for (&id, bytes) in &folded { decode_page(sb.page_size, id, bytes)?; }

        let new_sb = Superblock {
            feature_flags: merged_features, commit_seq: last.commit_seq,
            directory_root: last.directory_root, page_count: last.page_count, ..sb
        };
        let slot_image = new_sb.encode()?;
        st.pager.flush_deferred_detached()?;
        let mut pages: Vec<(PageId, Vec<u8>)> = folded.into_iter().collect();
        if !pages.is_empty() { st.pager.write_pages(&mut pages)?; }
        st.pager.cache().clear()?;
        if container.inner.syncing() && let Err(e) = st.pager.sync_barrier() {
            container.inner.poison(format!("fsync before WAL checkpoint superblock failed: {}", e.message));
            return Err(e);
        }
        let next_slot = {
            let mut meta = container.inner.meta.lock().unwrap_or_else(|e| e.into_inner());
            meta.sync_after_compaction(&st.pager, &sb, st.slot);
            1 - meta.durable_slot
        };
        if let Err(e) = st.pager.write_slot(next_slot, &slot_image) {
            container.inner.poison(format!("WAL checkpoint superblock write failed: {}", e.message));
            return Err(e);
        }
        if container.inner.syncing() {
            if let Err(e) = st.pager.sync_data() {
                container.inner.poison(format!("fsync after WAL checkpoint superblock failed: {}", e.message));
                return Err(e);
            }
            pgarbor_common::iocounts::note(|c| c.wal_syncs += 1);
        }
        container.inner.publish(ContainerState { pager: Arc::clone(&st.pager), sb: new_sb, slot: next_slot });
        {
            let mut meta = container.inner.meta.lock().unwrap_or_else(|e| e.into_inner());
            (meta.durable_sb, meta.durable_slot) = (new_sb, next_slot);
            (meta.durable_pager, meta.pending_durable) = (Arc::downgrade(&st.pager), None);
            container.inner.unlogged_deferred.store(false, Ordering::Release);
            container.inner.has_pending.store(false, Ordering::Release);
        }
        self.reset(new_sb.commit_seq, page_generation)?;
        Ok(Some(new_sb.commit_seq))
    }
}

/// Validate header identity/generation against `(expected_sb, expected_page_generation)`, read all
/// strictly monotonic CRC32C-verified frames, and stop cleanly at any torn or corrupt tail frame.
pub fn read_valid_frames(
    file: &dyn FileIo, path: &Path, expected_sb: &Superblock, expected_page_generation: u64,
) -> Result<WalRecoveryReport> {
    let file_bytes = file.len().map_err(|e| error::read_failed(path, &e))?;
    if file_bytes < WAL_HEADER_LEN as u64 {
        return Err(error::corrupt(format!(
            "micro-WAL \"{}\" is truncated: {file_bytes} bytes (header needs {WAL_HEADER_LEN})", path.display()
        )));
    }
    let mut hdr_buf = [0u8; WAL_HEADER_LEN];
    file.read_exact_at(0, &mut hdr_buf).map_err(|e| error::read_failed(path, &e))?;
    let header = WalHeader::decode(&hdr_buf)?;
    header.validate_against(expected_sb, expected_page_generation)?;

    let ps = header.page_size as usize;
    let entry_size = (ENTRY_ID_LEN + ps) as u64;
    let (mut offset, mut prev_seq) = (WAL_HEADER_LEN as u64, header.base_commit_seq);
    let (mut frames, mut stop_reason) = (Vec::new(), None);
    while offset < file_bytes {
        let remaining = file_bytes - offset;
        if remaining < WAL_FRAME_HEADER_LEN as u64 {
            stop_reason = Some(format!("torn frame header at offset {offset} ({remaining} bytes)"));
            break;
        }
        let mut fhdr = [0u8; WAL_FRAME_HEADER_LEN];
        file.read_exact_at(offset, &mut fhdr).map_err(|e| error::read_failed(path, &e))?;
        let parsed = match parse_frame_header(&fhdr, entry_size, remaining, prev_seq, offset) {
            Ok(p) => p,
            Err(reason) => { stop_reason = Some(reason); break; }
        };
        let frame_total_usize = match usize::try_from(parsed.frame_total) {
            Ok(n) => n,
            Err(_) => { stop_reason = Some(format!("frame size overflow at offset {offset}")); break; }
        };
        let mut body = vec![0u8; frame_total_usize - WAL_FRAME_HEADER_LEN];
        file.read_exact_at(offset + WAL_FRAME_HEADER_LEN as u64, &mut body)
            .map_err(|e| error::read_failed(path, &e))?;
        let crc_off = body.len() - WAL_FRAME_CRC_LEN;
        let stored_crc = match read_u32(&body, crc_off) {
            Ok(v) => v,
            Err(_) => { stop_reason = Some(format!("truncated frame CRC at offset {offset}")); break; }
        };
        let computed_crc = crc32c::crc32c_append(crc32c::crc32c(&fhdr), &body[..crc_off]);
        if stored_crc != computed_crc {
            stop_reason = Some(format!(
                "frame CRC32C mismatch at offset {offset}: stored 0x{stored_crc:08x}, computed 0x{computed_crc:08x}"
            ));
            break;
        }
        let pages = match decode_entries(&body[..crc_off], parsed.entry_count, ps, parsed.page_count) {
            Ok(p) => p,
            Err(reason) => { stop_reason = Some(format!("{reason} at offset {offset}")); break; }
        };
        prev_seq = parsed.commit_seq;
        offset += parsed.frame_total;
        if parsed.commit_seq > expected_sb.commit_seq {
            frames.push(WalCommitFrame {
                commit_seq: parsed.commit_seq, directory_root: parsed.directory_root,
                page_count: parsed.page_count, feature_flags: parsed.feature_flags, pages,
            });
        }
    }
    Ok(WalRecoveryReport {
        header, frames, valid_bytes: offset, file_bytes,
        truncated_tail: stop_reason.is_some(), stop_reason,
        ring_meta: None,
    })
}

struct ParsedFrameHeader {
    entry_count: u32, commit_seq: CommitSeq, directory_root: PageId,
    page_count: u64, feature_flags: u64, frame_total: u64,
}

fn parse_frame_header(
    fhdr: &[u8; WAL_FRAME_HEADER_LEN], entry_size: u64, remaining: u64, prev_seq: CommitSeq, offset: u64,
) -> std::result::Result<ParsedFrameHeader, String> {
    if fhdr[0..4] != WAL_FRAME_MAGIC { return Err(format!("bad frame magic at offset {offset}")); }
    let (entry_count, commit_seq) = (read_u32(fhdr, 4).map_err(|e| e.message.clone())?, CommitSeq(read_u64(fhdr, 8).map_err(|e| e.message.clone())?));
    let (directory_root, page_count) = (PageId(read_u64(fhdr, 16).map_err(|e| e.message.clone())?), read_u64(fhdr, 24).map_err(|e| e.message.clone())?);
    let (feature_flags, payload_len) = (read_u64(fhdr, 32).map_err(|e| e.message.clone())?, read_u64(fhdr, 40).map_err(|e| e.message.clone())?);
    let expected_payload = (entry_count as u64).checked_mul(entry_size).ok_or_else(|| format!("frame payload overflow at offset {offset}"))?;
    if payload_len != expected_payload { return Err(format!("frame payload length mismatch at offset {offset}")); }
    let frame_total = (WAL_FRAME_HEADER_LEN as u64).checked_add(payload_len).and_then(|n| n.checked_add(WAL_FRAME_CRC_LEN as u64)).ok_or_else(|| format!("frame size overflow at offset {offset}"))?;
    if frame_total > MAX_WAL_FRAME_BYTES { return Err(format!("frame size {frame_total} exceeds MAX_WAL_FRAME_BYTES at offset {offset}")); }
    if usize::try_from(frame_total).is_err() { return Err(format!("frame size {frame_total} overflows usize at offset {offset}")); }
    if frame_total > remaining { return Err(format!("torn frame payload at offset {offset} (need {frame_total}, have {remaining})")); }
    validate_frame_meta(commit_seq, directory_root, page_count, feature_flags).map_err(|e| format!("{} at offset {offset}", e.message))?;
    if commit_seq <= prev_seq { return Err(format!("non-monotonic commit_seq {} after {} at offset {offset}", commit_seq.0, prev_seq.0)); }
    Ok(ParsedFrameHeader { entry_count, commit_seq, directory_root, page_count, feature_flags, frame_total })
}

fn decode_entries(
    payload: &[u8], entry_count: u32, ps: usize, page_count: u64,
) -> std::result::Result<Vec<(PageId, Vec<u8>)>, String> {
    let entry_len = ENTRY_ID_LEN + ps;
    let (mut out, mut seen, mut pos) = (Vec::with_capacity(entry_count as usize), BTreeSet::new(), 0usize);
    for _ in 0..entry_count {
        let id = PageId(read_u64(payload, pos).map_err(|e| e.message.clone())?);
        if id.is_none() || id.0 > page_count {
            return Err(format!("page id {} out of range 1..={page_count}", id.0));
        }
        if !seen.insert(id) {
            return Err(format!("duplicate page id {} in frame", id.0));
        }
        let img = payload.get(pos + ENTRY_ID_LEN..pos + entry_len)
            .ok_or_else(|| "truncated page entry".to_string())?;
        out.push((id, img.to_vec()));
        pos += entry_len;
    }
    Ok(out)
}

/// Error returned when micro-WAL is requested or present on an encrypted container.
pub fn wal_enc_error() -> PgError {
    PgError::unimplemented("STORAGE-WAL-ENC", "micro-WAL does not support encrypted containers")
}

/// Read the highest recorded `page_generation` across `Mfile_identity` (24-byte LE binary record:
/// `dev`, `ino`, `page_generation`), `Mbackup_identity` (JSON `SourceIdentity`), and
/// `Mpage_generation` (8-byte LE `u64`).
pub fn read_page_generation_kv(dir: &dyn pgarbor_common::KvRead) -> Result<u64> {
    let id_gen = match dir.get(b"Mfile_identity")? {
        Some(bytes) => {
            if bytes.len() != 24 {
                return Err(error::corrupt("bad file identity marker"));
            }
            read_u64(&bytes, 16)?
        }
        None => 0,
    };
    let bkp_gen = match dir.get(crate::backup::META_BACKUP_IDENTITY)? {
        Some(b) => serde_json::from_slice::<crate::backup::SourceIdentity>(&b)
            .map_err(|e| error::corrupt(format!("bad backup identity metadata: {e}")))?
            .page_generation,
        None => 0,
    };
    let repl_gen = match dir.get(b"Mpage_generation")? {
        Some(b) => {
            if b.len() != 8 {
                return Err(PgError::corruption("malformed Mpage_generation"));
            }
            read_u64(&b, 0)?
        }
        None => 0,
    };
    Ok(id_gen.max(bkp_gen).max(repl_gen))
}

/// Read the highest recorded `page_generation` from a container snapshot's directory tree.
pub fn read_directory_page_generation(snap: &crate::container::Snapshot) -> Result<u64> {
    read_page_generation_kv(&snap.directory())
}

/// Maximum retry attempts waiting for concurrent deferred writers to quiesce during WAL
/// attach, detach, or page-generation updates.
pub const MAX_WAL_QUIESCE_RETRIES: usize = 64;

fn wal_quiesce_error(op: &str) -> PgError {
    PgError::new(
        pgarbor_common::SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
        format!("cannot {op}: concurrent deferred writers did not quiesce after {MAX_WAL_QUIESCE_RETRIES} retries"),
    )
}

impl Container {
    /// Attach an open/created [`MicroWal`] with its matching `page_generation`.
    pub fn attach_wal(&self, wal: MicroWal, page_generation: u64) {
        let _dur = self.inner.slot_sync.lock().unwrap_or_else(|e| e.into_inner());
        self.inner.wal_page_generation.store(page_generation, Ordering::Release);
        *self.inner.wal.lock().unwrap_or_else(|e| e.into_inner()) = Some(wal);
    }
    pub fn has_wal(&self) -> bool { self.inner.wal.lock().unwrap_or_else(|e| e.into_inner()).is_some() }
    pub fn wal_page_generation(&self) -> u64 { self.inner.wal_page_generation.load(Ordering::Acquire) }
    /// Flush pending durable frames, update the stored `page_generation`, and reset any attached
    /// micro-WAL under `writer -> slot_sync -> wal` so subsequent commits match.
    pub fn update_wal_page_generation(&self, page_generation: u64) -> Result<()> {
        if self.inner.read_only { return Ok(()); }
        for _ in 0..MAX_WAL_QUIESCE_RETRIES {
            self.flush_durable()?;
            let _writer = self.inner.writer.lock().unwrap_or_else(|e| e.into_inner());
            let _dur = self.inner.slot_sync.lock().unwrap_or_else(|e| e.into_inner());
            self.inner.check_writable()?;
            if self.inner.has_pending.load(Ordering::Acquire) { continue; }
            let sb = self.inner.current().sb;
            self.inner.wal_page_generation.store(page_generation, Ordering::Release);
            let mut wal_guard = self.inner.wal.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(wal) = wal_guard.as_mut()
                && let Err(e) = wal.reset(sb.commit_seq, page_generation)
            {
                self.inner.poison(format!("WAL page_generation reset failed: {}", e.message));
                return Err(e);
            }
            return Ok(());
        }
        Err(wal_quiesce_error("update micro-WAL page_generation"))
    }
    /// Remove the attached WAL handle (dropping the file handle first) and unlink `<path>.wal`.
    pub fn unlink_wal_clean(&self) -> Result<()> {
        let _dur = self.inner.slot_sync.lock().unwrap_or_else(|e| e.into_inner());
        unlink_wal_under_slot_sync(&self.inner)
    }
    /// Flush any pending durable commits under `writer -> slot_sync` and unlink `<path>.wal`.
    pub fn detach_and_unlink_wal(&self) -> Result<()> {
        for _ in 0..MAX_WAL_QUIESCE_RETRIES {
            self.flush_durable()?;
            let _writer = self.inner.writer.lock().unwrap_or_else(|e| e.into_inner());
            let _dur = self.inner.slot_sync.lock().unwrap_or_else(|e| e.into_inner());
            if self.inner.has_pending.load(Ordering::Acquire) { continue; }
            return unlink_wal_under_slot_sync(&self.inner);
        }
        Err(wal_quiesce_error("detach micro-WAL"))
    }
    /// Create and attach `<path>.wal` for the current container superblock and `page_generation`.
    pub fn create_and_attach_wal(&self, page_generation: u64) -> Result<()> {
        if self.inner.read_only { return Ok(()); }
        for _ in 0..MAX_WAL_QUIESCE_RETRIES {
            self.flush_durable()?;
            let _writer = self.inner.writer.lock().unwrap_or_else(|e| e.into_inner());
            let _dur = self.inner.slot_sync.lock().unwrap_or_else(|e| e.into_inner());
            self.inner.check_writable()?;
            if self.inner.has_pending.load(Ordering::Acquire) { continue; }
            let sb = self.inner.current().sb;
            let hdr = WalHeader {
                db_uuid: sb.db_uuid,
                page_size: sb.page_size,
                base_commit_seq: sb.commit_seq,
                base_page_generation: page_generation,
            };
            let wal = MicroWal::create(self.inner.vfs.clone(), &wal_path_for(&self.inner.path), hdr, self.inner.sync)?;
            self.inner.wal_page_generation.store(page_generation, Ordering::Release);
            *self.inner.wal.lock().unwrap_or_else(|e| e.into_inner()) = Some(wal);
            return Ok(());
        }
        Err(wal_quiesce_error("create and attach micro-WAL"))
    }
}

/// Attempt the 1-flush micro-WAL fast path for `tx`. Caller holds `tx.guard` (`writer`).
/// Lock order: `writer -> slot_sync -> wal -> deferred -> {meta, state}`.
pub(crate) fn try_commit_wal(
    tx: &mut WriteTxn<'_>, page_count: u64, new_features: u64,
) -> Result<Option<(CommitSeq, bool)>> {
    if tx.new_wal_page_generation.is_some()
        || !tx.spilled.is_empty()
        || tx.inner.unlogged_deferred.load(Ordering::Acquire)
        || tx.inner.vfs.is_encrypted()
        || (new_features & FEATURE_ENCRYPTED_PAGES) != 0
    {
        return Ok(None);
    }
    let ps = tx.pager.page_size();
    let Some(frame_bytes) = frame_len_for(ps, tx.dirty.len()) else { return Ok(None); };
    let dirty_bytes = (tx.dirty.len() as u64).saturating_mul(u64::from(ps));
    if frame_bytes > MAX_WAL_FRAME_BYTES
        || tx.pager.deferred_bytes().saturating_add(dirty_bytes) > crate::pager::pager::DEFERRED_FLUSH_BYTES as u64
    {
        return Ok(None);
    }
    let _dur = tx.inner.slot_sync.lock().unwrap_or_else(|e| e.into_inner());
    tx.inner.check_writable()?;
    let mut wal_guard = tx.inner.wal.lock().unwrap_or_else(|e| e.into_inner());
    let Some(wal) = wal_guard.as_mut() else { return Ok(None); };
    if wal.is_poisoned() || wal.write_offset() >= WAL_MAX_BYTES || tx.commit_seq <= wal.last_commit_seq() {
        return Ok(None);
    }
    let wal_offset = match wal.append_dirty_pages(tx.commit_seq, tx.directory_root, page_count, new_features, &tx.dirty) {
        Ok(off) => off,
        Err(e) => {
            if wal.is_poisoned() {
                tx.inner.poison(format!("WAL sync failed: {}", e.message));
            }
            return Err(e);
        }
    };
    let new_sb = Superblock {
        commit_seq: tx.commit_seq, directory_root: tx.directory_root,
        page_count, feature_flags: new_features, ..tx.base
    };
    let grown = page_count.saturating_sub(tx.base.page_count);
    pgarbor_common::iocounts::note(|c| {
        c.wal_records += 1;
        c.wal_bytes += frame_bytes;
        c.extends += grown;
        c.extend_bytes += grown * u64::from(ps);
    });
    let dirty = std::mem::take(&mut tx.dirty);
    let _ = tx.pager.cache().insert_refs(dirty.values());
    let _ = tx.pager.stage_deferred(dirty);
    let target_slot = {
        let mut meta = tx.inner.meta.lock().unwrap_or_else(|e| e.into_inner());
        meta.sync_after_compaction(&tx.pager, &tx.base, tx.base_slot);
        meta.pending_durable = Some(new_sb);
        tx.inner.has_pending.store(true, Ordering::Release);
        1 - meta.durable_slot
    };
    tx.inner.publish(ContainerState { pager: tx.pager.clone(), sb: new_sb, slot: target_slot });
    tx.guard.commits += 1;
    Ok(Some((new_sb.commit_seq, wal_offset >= WAL_CHECKPOINT_BYTES)))
}

/// Reset the attached micro-WAL after a CoW fallback commit or durable flush.
/// Caller holds `slot_sync` (and `writer` for CoW fallback).
pub(crate) fn reset_wal_locked(inner: &ContainerInner, seq: CommitSeq, only_if_flushed: bool) -> Result<()> {
    let mut wal_guard = inner.wal.lock().unwrap_or_else(|e| e.into_inner());
    let Some(wal) = wal_guard.as_mut() else { return Ok(()); };
    if only_if_flushed && (wal.frames_written() == 0 || wal.last_commit_seq() > seq) {
        return Ok(());
    }
    let pg = inner.wal_page_generation.load(Ordering::Acquire);
    wal.reset(seq, pg)
}


fn unlink_wal_under_slot_sync(inner: &ContainerInner) -> Result<()> {
    let wal_path = inner.wal.lock().unwrap_or_else(|e| e.into_inner()).take().map(|w| w.path().to_path_buf());
    let Some(wal_path) = wal_path else { return Ok(()); };
    match inner.vfs.remove_file(&wal_path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(PgError::io(&format!("could not remove file \"{}\"", wal_path.display()), &e)),
    }
    if inner.syncing() {
        let dir = parent_dir(&wal_path);
        inner.vfs.sync_dir(&dir).map_err(|e| error::fsync_failed(&dir, &e))?;
    }
    Ok(())
}

fn validate_frame_meta(commit_seq: CommitSeq, directory_root: PageId, page_count: u64, feature_flags: u64) -> Result<()> {
    if commit_seq.0 == 0 || commit_seq.0 == u64::MAX {
        return Err(PgError::internal(format!("invalid WAL commit_seq {}", commit_seq.0)));
    }
    if directory_root.0 > page_count {
        return Err(PgError::internal(format!("WAL directory_root {} beyond page_count {page_count}", directory_root.0)));
    }
    if (feature_flags & FEATURE_ENCRYPTED_PAGES) != 0 {
        return Err(wal_enc_error());
    }
    let unknown = feature_flags & FEATURE_REQUIRED_MASK & !KNOWN_FEATURES;
    if unknown != 0 {
        return Err(PgError::internal(format!("unsupported WAL feature flags 0x{unknown:016x}")));
    }
    Ok(())
}

fn sync_wal_file(file: &dyn FileIo, path: &Path) -> Result<()> {
    file.sync_data().map_err(|e| error::fsync_failed(path, &e))?;
    pgarbor_common::iocounts::note(|c| c.wal_syncs += 1);
    Ok(())
}

fn read_u32(bytes: &[u8], off: usize) -> Result<u32> {
    let s = bytes.get(off..off + 4).ok_or_else(|| PgError::internal("WAL u32 field out of bounds"))?;
    let mut b = [0u8; 4]; b.copy_from_slice(s); Ok(u32::from_le_bytes(b))
}

fn read_u64(bytes: &[u8], off: usize) -> Result<u64> {
    let s = bytes.get(off..off + 8).ok_or_else(|| PgError::internal("WAL u64 field out of bounds"))?;
    let mut b = [0u8; 8]; b.copy_from_slice(s); Ok(u64::from_le_bytes(b))
}

#[cfg(test)]
#[path = "wal_tests.rs"]
mod tests;
