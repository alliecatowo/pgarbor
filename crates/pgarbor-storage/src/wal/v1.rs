//! Legacy sequential CRC32C-framed micro-WAL sidecar (`PGAWAL01`, amendment `storage-micro-wal`).
//!
//! Kept for backwards-compatible reading and upgrading existing `PGAWAL01` sidecars to `PGAWAL02`
//! as well as direct `MicroWal` API callers.

#[path = "v1_codec.rs"]
mod v1_codec;
pub(crate) use v1_codec::{decode_v1_header, encode_v1_header, read_valid_v1_frames};

use super::{
    fold_and_apply_checkpoint, reject_encrypted, sync_wal_file, validate_frame_meta,
    WalCommitFrame, WalHeader, WalRecoveryReport, ENTRY_ID_LEN, MAX_WAL_FRAME_BYTES,
};
use crate::container::{Container, SyncMode};
use crate::error;
use crate::format::consts::{payload_capacity, PAGE_HEADER_LEN, PAGE_MAGIC};
use crate::format::page::{page_checksum, PageRef};
use crate::format::superblock::Superblock;
use crate::io::{parent_dir, sibling_path, FileIo, OpenMode, Vfs};
use pgarbor_common::{CommitSeq, PageId, PgError, Result};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Header fields and constants for `PGAWAL01`.
pub const WAL_MAGIC: [u8; 8] = *b"PGAWAL01";
pub const WAL_HEADER_LEN: usize = 52;
pub const WAL_FRAME_MAGIC: [u8; 4] = *b"PGWF";
pub const WAL_FRAME_HEADER_LEN: usize = 48;
pub const WAL_FRAME_CRC_LEN: usize = 4;

/// Encoded byte length of a `PGAWAL01` frame carrying `dirty_pages` entries of `page_size` bytes.
pub fn frame_len_for(page_size: u32, dirty_pages: usize) -> Option<u64> {
    let entry_size = (ENTRY_ID_LEN as u64).checked_add(u64::from(page_size))?;
    let payload_len = (dirty_pages as u64).checked_mul(entry_size)?;
    (WAL_FRAME_HEADER_LEN as u64)
        .checked_add(payload_len)?
        .checked_add(WAL_FRAME_CRC_LEN as u64)
}

/// Append-only sequential `PGAWAL01` micro-WAL handle.
pub struct MicroWal {
    vfs: Arc<dyn Vfs>,
    pub(super) file: Option<Box<dyn FileIo>>,
    path: PathBuf,
    header: WalHeader,
    pub(super) write_offset: u64,
    last_commit_seq: CommitSeq,
    sync: SyncMode,
    frames_written: u64,
    poisoned: Option<String>,
    scratch: Vec<u8>,
}

impl MicroWal {
    fn check_healthy(&self) -> Result<()> {
        if let Some(reason) = &self.poisoned {
            return Err(PgError::internal(format!(
                "micro-WAL \"{}\" is poisoned: {reason}",
                self.path.display()
            )));
        }
        Ok(())
    }

    fn file_ref(&self) -> Result<&dyn FileIo> {
        self.file.as_deref().ok_or_else(|| {
            PgError::internal(format!("micro-WAL \"{}\" handle is closed", self.path.display()))
        })
    }

    /// Create or replace a `PGAWAL01` micro-WAL file atomically via `<path>.tmp`, `sync_data`,
    /// `rename`, and `sync_dir`, then reopen read-write.
    pub fn create(vfs: Arc<dyn Vfs>, path: &Path, header: WalHeader, sync: SyncMode) -> Result<MicroWal> {
        reject_encrypted(vfs.as_ref(), 0)?;
        let encoded = header.encode()?;
        let tmp_path = sibling_path(path, ".tmp");
        if vfs.exists(&tmp_path).unwrap_or(false) {
            let _ = vfs.remove_file(&tmp_path);
        }
        let tmp = vfs
            .open(&tmp_path, OpenMode::CreateTruncate)
            .map_err(|e| error::open_failed(&tmp_path, &e))?;
        let prep = (|| -> Result<()> {
            tmp.write_all_at(0, &encoded)
                .map_err(|e| error::write_failed(&tmp_path, &e))?;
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
        let file = vfs
            .open(path, OpenMode::ReadWrite)
            .map_err(|e| error::open_failed(path, &e))?;
        Ok(MicroWal {
            vfs,
            file: Some(file),
            path: path.to_path_buf(),
            header,
            write_offset: WAL_HEADER_LEN as u64,
            last_commit_seq: header.base_commit_seq,
            sync,
            frames_written: 0,
            poisoned: None,
            scratch: Vec::new(),
        })
    }

    /// Open an existing `PGAWAL01` micro-WAL file, validate against `(expected_sb, expected_page_generation)`,
    /// recover valid monotonic frames, clean up any stale `.tmp`, and truncate any torn/corrupt tail.
    pub fn open(
        vfs: Arc<dyn Vfs>,
        path: &Path,
        expected_sb: &Superblock,
        expected_page_generation: u64,
        sync: SyncMode,
    ) -> Result<(MicroWal, WalRecoveryReport)> {
        reject_encrypted(vfs.as_ref(), expected_sb.feature_flags)?;
        let tmp = sibling_path(path, ".tmp");
        if vfs.exists(&tmp).unwrap_or(false) {
            let _ = vfs.remove_file(&tmp);
        }
        let file = vfs
            .open(path, OpenMode::ReadWrite)
            .map_err(|e| error::open_failed(path, &e))?;
        let report = read_valid_v1_frames(file.as_ref(), path, expected_sb, expected_page_generation)?;
        if report.truncated_tail && report.valid_bytes < report.file_bytes {
            file.set_len(report.valid_bytes)
                .map_err(|e| error::write_failed(path, &e))?;
            if sync == SyncMode::Full {
                sync_wal_file(file.as_ref(), path)?;
            }
        }
        let last_commit_seq = report
            .frames
            .last()
            .map_or(expected_sb.commit_seq, |f| f.commit_seq);
        let wal = MicroWal {
            vfs,
            file: Some(file),
            path: path.to_path_buf(),
            header: report.header,
            write_offset: report.valid_bytes,
            last_commit_seq,
            sync,
            frames_written: report.frames.len() as u64,
            poisoned: None,
            scratch: Vec::new(),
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
                "WAL commit_seq {} must be strictly greater than {}",
                frame.commit_seq.0, self.last_commit_seq.0
            )));
        }
        let encoded = frame.encode(self.header.page_size)?;
        let next_offset = self
            .write_offset
            .checked_add(encoded.len() as u64)
            .ok_or_else(|| PgError::internal("WAL file offset overflow"))?;
        let file = self.file_ref()?;
        file.write_all_at(self.write_offset, &encoded)
            .map_err(|e| error::write_failed(&self.path, &e))?;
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

    /// Encode and append dirty pages directly into one reusable contiguous buffer with
    /// **1 sequential `write_all_at` + 1 `sync_data()`**.
    pub fn append_dirty_pages<S: std::hash::BuildHasher>(
        &mut self,
        commit_seq: CommitSeq,
        directory_root: PageId,
        page_count: u64,
        feature_flags: u64,
        dirty: &HashMap<u64, PageRef, S>,
    ) -> Result<u64> {
        self.check_healthy()?;
        if commit_seq <= self.last_commit_seq {
            return Err(PgError::internal(format!(
                "WAL commit_seq {} must be strictly greater than {}",
                commit_seq.0, self.last_commit_seq.0
            )));
        }
        validate_frame_meta(commit_seq, directory_root, page_count, feature_flags)?;
        let ps_u32 = self.header.page_size;
        let ps = ps_u32 as usize;
        let cap = payload_capacity(ps_u32);
        let entry_count = u32::try_from(dirty.len())
            .map_err(|_| PgError::internal("WAL frame has more than u32::MAX pages"))?;
        let total_u64 = frame_len_for(ps_u32, dirty.len())
            .ok_or_else(|| PgError::internal("WAL frame size overflow"))?;
        if total_u64 > MAX_WAL_FRAME_BYTES {
            return Err(PgError::internal(format!(
                "WAL frame size {total_u64} exceeds MAX_WAL_FRAME_BYTES ({MAX_WAL_FRAME_BYTES})"
            )));
        }
        let total_len = usize::try_from(total_u64)
            .map_err(|_| PgError::internal("WAL frame too large"))?;
        let payload_len = (entry_count as u64) * (ENTRY_ID_LEN as u64 + u64::from(ps_u32));
        for (&id, page) in dirty {
            if id == 0 || id > page_count || page.id.0 != id {
                return Err(PgError::internal(format!(
                    "WAL page id {id} invalid or out of 1..={page_count}"
                )));
            }
            if page.payload.len() > cap {
                return Err(PgError::internal(format!(
                    "payload length {} exceeds page capacity {cap}",
                    page.payload.len()
                )));
            }
        }
        let next_offset = self
            .write_offset
            .checked_add(total_u64)
            .ok_or_else(|| PgError::internal("WAL file offset overflow"))?;
        let buf = &mut self.scratch;
        buf.clear();
        buf.resize(total_len, 0);
        buf[0..4].copy_from_slice(&WAL_FRAME_MAGIC);
        buf[4..8].copy_from_slice(&entry_count.to_le_bytes());
        buf[8..16].copy_from_slice(&commit_seq.0.to_le_bytes());
        buf[16..24].copy_from_slice(&directory_root.0.to_le_bytes());
        buf[24..32].copy_from_slice(&page_count.to_le_bytes());
        buf[32..40].copy_from_slice(&feature_flags.to_le_bytes());
        buf[40..48].copy_from_slice(&payload_len.to_le_bytes());
        let mut pos = WAL_FRAME_HEADER_LEN;
        for (&id, page) in dirty {
            buf[pos..pos + ENTRY_ID_LEN].copy_from_slice(&id.to_le_bytes());
            let slot = &mut buf[pos + ENTRY_ID_LEN..pos + ENTRY_ID_LEN + ps];
            let mut hdr = [0u8; PAGE_HEADER_LEN];
            hdr[0..4].copy_from_slice(&PAGE_MAGIC.to_le_bytes());
            hdr[4] = page.kind.as_u8();
            hdr[8..16].copy_from_slice(&page.id.0.to_le_bytes());
            hdr[16..24].copy_from_slice(&page.commit_seq.0.to_le_bytes());
            let payload_u32 = u32::try_from(page.payload.len())
                .map_err(|_| PgError::internal("WAL page payload exceeds u32"))?;
            hdr[28..32].copy_from_slice(&payload_u32.to_le_bytes());
            let p_crc = page_checksum(&hdr, &page.payload);
            hdr[24..28].copy_from_slice(&p_crc.to_le_bytes());
            slot[..PAGE_HEADER_LEN].copy_from_slice(&hdr);
            slot[PAGE_HEADER_LEN..PAGE_HEADER_LEN + page.payload.len()]
                .copy_from_slice(&page.payload);
            pos += ENTRY_ID_LEN + ps;
        }
        let f_crc = crc32c::crc32c(&buf[..pos]);
        buf[pos..pos + WAL_FRAME_CRC_LEN].copy_from_slice(&f_crc.to_le_bytes());
        let file = self.file.as_deref().ok_or_else(|| {
            PgError::internal(format!("micro-WAL \"{}\" handle is closed", self.path.display()))
        })?;
        file.write_all_at(self.write_offset, &buf[..total_len])
            .map_err(|e| error::write_failed(&self.path, &e))?;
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

    /// Atomically rewrite the WAL header via `<path>.tmp`, `sync_data`, `rename`, and `sync_dir`.
    pub fn reset(&mut self, base_commit_seq: CommitSeq, base_page_generation: u64) -> Result<()> {
        self.check_healthy()?;
        let new_header = WalHeader {
            db_uuid: self.header.db_uuid,
            page_size: self.header.page_size,
            base_commit_seq,
            base_page_generation,
        };
        let encoded = new_header.encode()?;
        let tmp_path = sibling_path(&self.path, ".tmp");
        let tmp = self
            .vfs
            .open(&tmp_path, OpenMode::CreateTruncate)
            .map_err(|e| error::open_failed(&tmp_path, &e))?;
        let prep = (|| -> Result<()> {
            tmp.write_all_at(0, &encoded)
                .map_err(|e| error::write_failed(&tmp_path, &e))?;
            if self.sync == SyncMode::Full {
                sync_wal_file(tmp.as_ref(), &tmp_path)?;
            }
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
                Err(re) => {
                    self.poisoned = Some(format!("reopen after failed WAL reset failed: {re}"));
                }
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

    /// Fold all valid un-checkpointed `PGAWAL01` frames into `container`, then reset the WAL.
    pub fn checkpoint_into(
        &mut self,
        container: &Container,
        page_generation: u64,
    ) -> Result<Option<CommitSeq>> {
        self.check_healthy()?;
        container.inner.check_writable()?;
        let _writer = container.inner.writer.lock().unwrap_or_else(|e| e.into_inner());
        let _slot_sync = container.inner.slot_sync.lock().unwrap_or_else(|e| e.into_inner());
        container.inner.check_writable()?;

        let st = container.inner.current();
        let sb = st.sb;
        reject_encrypted(container.vfs().as_ref(), sb.feature_flags)?;
        let report = read_valid_v1_frames(self.file_ref()?, &self.path, &sb, page_generation)?;
        if report.frames.is_empty() {
            if report.truncated_tail
                || report.header.base_commit_seq != sb.commit_seq
                || report.file_bytes > WAL_HEADER_LEN as u64
            {
                self.reset(sb.commit_seq, page_generation)?;
            }
            return Ok(None);
        }
        let new_seq = fold_and_apply_checkpoint(container, &st, &report.frames)?;
        self.reset(new_seq, page_generation)?;
        Ok(Some(new_seq))
    }
}
