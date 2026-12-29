//! Legacy sequential CRC32C-framed micro-WAL sidecar (`PGAWAL01`, amendment `storage-micro-wal`).
//!
//! Kept for backwards-compatible reading and upgrading existing `PGAWAL01` sidecars to `PGAWAL02`
//! as well as direct `MicroWal` API callers.

use super::{
    decode_entries, fold_and_apply_checkpoint, read_u32, read_u64, reject_encrypted, sync_wal_file,
    validate_frame_meta, WalCommitFrame, WalHeader, WalRecoveryReport, ENTRY_ID_LEN,
    MAX_WAL_FRAME_BYTES,
};
use crate::container::{Container, SyncMode};
use crate::error;
use crate::format::consts::{is_valid_page_size, payload_capacity, PAGE_HEADER_LEN, PAGE_MAGIC};
use crate::format::page::{page_checksum, PageRef};
use crate::format::superblock::Superblock;
use crate::io::{parent_dir, sibling_path, FileIo, OpenMode, Vfs};
use pgarbor_common::{CommitSeq, DatabaseUuid, PageId, PgError, Result};
use std::collections::{BTreeSet, HashMap};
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

pub(crate) fn encode_v1_header(h: &WalHeader) -> Result<[u8; WAL_HEADER_LEN]> {
    if !is_valid_page_size(h.page_size) {
        return Err(PgError::internal(format!("invalid WAL page size {}", h.page_size)));
    }
    if h.base_commit_seq.0 == 0 {
        return Err(PgError::internal("invalid WAL base_commit_seq 0"));
    }
    let mut out = [0u8; WAL_HEADER_LEN];
    out[0..8].copy_from_slice(&WAL_MAGIC);
    out[8..24].copy_from_slice(&h.db_uuid.0);
    out[24..28].copy_from_slice(&h.page_size.to_le_bytes());
    out[32..40].copy_from_slice(&h.base_commit_seq.0.to_le_bytes());
    out[40..48].copy_from_slice(&h.base_page_generation.to_le_bytes());
    let crc = crc32c::crc32c(&out[0..48]);
    out[48..52].copy_from_slice(&crc.to_le_bytes());
    Ok(out)
}

pub(crate) fn decode_v1_header(bytes: &[u8]) -> Result<WalHeader> {
    let b = bytes.get(..WAL_HEADER_LEN).ok_or_else(|| {
        error::corrupt(format!(
            "micro-WAL header truncated: {} of {WAL_HEADER_LEN} bytes",
            bytes.len()
        ))
    })?;
    if b[0..8] != WAL_MAGIC {
        return Err(error::corrupt("micro-WAL header has bad magic"));
    }
    let (stored, computed) = (read_u32(b, 48)?, crc32c::crc32c(&b[0..48]));
    if stored != computed {
        return Err(error::corrupt(format!(
            "micro-WAL header CRC32C mismatch: stored 0x{stored:08x}, computed 0x{computed:08x}"
        )));
    }
    let page_size = read_u32(b, 24)?;
    if !is_valid_page_size(page_size) {
        return Err(error::corrupt(format!("micro-WAL header has invalid page size {page_size}")));
    }
    if read_u32(b, 28)? != 0 {
        return Err(error::corrupt("micro-WAL header reserved field is nonzero"));
    }
    let base_commit_seq = read_u64(b, 32)?;
    if base_commit_seq == 0 {
        return Err(error::corrupt("micro-WAL header has invalid base_commit_seq 0"));
    }
    let mut uuid = [0u8; 16];
    uuid.copy_from_slice(&b[8..24]);
    Ok(WalHeader {
        db_uuid: DatabaseUuid(uuid),
        page_size,
        base_commit_seq: CommitSeq(base_commit_seq),
        base_page_generation: read_u64(b, 40)?,
    })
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
            hdr[28..32].copy_from_slice(&(page.payload.len() as u32).to_le_bytes());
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

/// Read and verify all strictly monotonic CRC32C-checked `PGAWAL01` frames.
pub(crate) fn read_valid_v1_frames(
    file: &dyn FileIo,
    path: &Path,
    expected_sb: &Superblock,
    expected_page_generation: u64,
) -> Result<WalRecoveryReport> {
    let file_bytes = file.len().map_err(|e| error::read_failed(path, &e))?;
    if file_bytes < WAL_HEADER_LEN as u64 {
        return Err(error::corrupt(format!(
            "micro-WAL \"{}\" is truncated: {file_bytes} bytes (header needs {WAL_HEADER_LEN})",
            path.display()
        )));
    }
    let mut hdr_buf = [0u8; WAL_HEADER_LEN];
    file.read_exact_at(0, &mut hdr_buf)
        .map_err(|e| error::read_failed(path, &e))?;
    let header = WalHeader::decode(&hdr_buf)?;
    header.validate_against(expected_sb, expected_page_generation)?;

    let ps = header.page_size as usize;
    let entry_size = (ENTRY_ID_LEN + ps) as u64;
    let (mut offset, mut prev_seq) = (WAL_HEADER_LEN as u64, header.base_commit_seq);
    let (mut frames, mut stop_reason) = (Vec::new(), None);
    while offset < file_bytes {
        let remaining = file_bytes - offset;
        if remaining < WAL_FRAME_HEADER_LEN as u64 {
            stop_reason = Some(format!(
                "torn frame header at offset {offset} ({remaining} bytes)"
            ));
            break;
        }
        let mut fhdr = [0u8; WAL_FRAME_HEADER_LEN];
        file.read_exact_at(offset, &mut fhdr)
            .map_err(|e| error::read_failed(path, &e))?;
        let parsed = match parse_frame_header(&fhdr, entry_size, remaining, prev_seq, offset) {
            Ok(p) => p,
            Err(reason) => {
                stop_reason = Some(reason);
                break;
            }
        };
        let frame_total_usize = match usize::try_from(parsed.frame_total) {
            Ok(n) => n,
            Err(_) => {
                stop_reason = Some(format!("frame size overflow at offset {offset}"));
                break;
            }
        };
        let mut body = vec![0u8; frame_total_usize - WAL_FRAME_HEADER_LEN];
        file.read_exact_at(offset + WAL_FRAME_HEADER_LEN as u64, &mut body)
            .map_err(|e| error::read_failed(path, &e))?;
        let crc_off = body.len() - WAL_FRAME_CRC_LEN;
        let stored_crc = match read_u32(&body, crc_off) {
            Ok(v) => v,
            Err(_) => {
                stop_reason = Some(format!("truncated frame CRC at offset {offset}"));
                break;
            }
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
            Err(reason) => {
                stop_reason = Some(format!("{reason} at offset {offset}"));
                break;
            }
        };
        prev_seq = parsed.commit_seq;
        offset += parsed.frame_total;
        if parsed.commit_seq > expected_sb.commit_seq {
            frames.push(WalCommitFrame {
                commit_seq: parsed.commit_seq,
                directory_root: parsed.directory_root,
                page_count: parsed.page_count,
                feature_flags: parsed.feature_flags,
                pages,
            });
        }
    }
    Ok(WalRecoveryReport {
        header,
        frames,
        valid_bytes: offset,
        file_bytes,
        truncated_tail: stop_reason.is_some(),
        stop_reason,
        ring_meta: None,
    })
}

struct ParsedFrameHeader {
    entry_count: u32,
    commit_seq: CommitSeq,
    directory_root: PageId,
    page_count: u64,
    feature_flags: u64,
    frame_total: u64,
}

fn parse_frame_header(
    fhdr: &[u8; WAL_FRAME_HEADER_LEN],
    entry_size: u64,
    remaining: u64,
    prev_seq: CommitSeq,
    offset: u64,
) -> std::result::Result<ParsedFrameHeader, String> {
    if fhdr[0..4] != WAL_FRAME_MAGIC {
        return Err(format!("bad frame magic at offset {offset}"));
    }
    let entry_count = read_u32(fhdr, 4).map_err(|e| e.message.clone())?;
    let commit_seq = CommitSeq(read_u64(fhdr, 8).map_err(|e| e.message.clone())?);
    let directory_root = PageId(read_u64(fhdr, 16).map_err(|e| e.message.clone())?);
    let page_count = read_u64(fhdr, 24).map_err(|e| e.message.clone())?;
    let feature_flags = read_u64(fhdr, 32).map_err(|e| e.message.clone())?;
    let payload_len = read_u64(fhdr, 40).map_err(|e| e.message.clone())?;
    let expected_payload = (entry_count as u64)
        .checked_mul(entry_size)
        .ok_or_else(|| format!("frame payload overflow at offset {offset}"))?;
    if payload_len != expected_payload {
        return Err(format!("frame payload length mismatch at offset {offset}"));
    }
    let frame_total = (WAL_FRAME_HEADER_LEN as u64)
        .checked_add(payload_len)
        .and_then(|n| n.checked_add(WAL_FRAME_CRC_LEN as u64))
        .ok_or_else(|| format!("frame size overflow at offset {offset}"))?;
    if frame_total > MAX_WAL_FRAME_BYTES {
        return Err(format!(
            "frame size {frame_total} exceeds MAX_WAL_FRAME_BYTES at offset {offset}"
        ));
    }
    if usize::try_from(frame_total).is_err() {
        return Err(format!("frame size {frame_total} overflows usize at offset {offset}"));
    }
    if frame_total > remaining {
        return Err(format!(
            "torn frame payload at offset {offset} (need {frame_total}, have {remaining})"
        ));
    }
    validate_frame_meta(commit_seq, directory_root, page_count, feature_flags)
        .map_err(|e| format!("{} at offset {offset}", e.message))?;
    if commit_seq <= prev_seq {
        return Err(format!(
            "non-monotonic commit_seq {} after {} at offset {offset}",
            commit_seq.0, prev_seq.0
        ));
    }
    Ok(ParsedFrameHeader {
        entry_count,
        commit_seq,
        directory_root,
        page_count,
        feature_flags,
        frame_total,
    })
}

impl WalCommitFrame {
    /// Validate invariants and encode into a single contiguous `PGAWAL01` frame buffer.
    pub fn encode(&self, page_size: u32) -> Result<Vec<u8>> {
        if !is_valid_page_size(page_size) {
            return Err(PgError::internal(format!("invalid WAL page size {page_size}")));
        }
        validate_frame_meta(self.commit_seq, self.directory_root, self.page_count, self.feature_flags)?;
        let entry_count = u32::try_from(self.pages.len())
            .map_err(|_| PgError::internal("WAL frame has more than u32::MAX pages"))?;
        let ps = page_size as usize;
        let entry_size = ENTRY_ID_LEN
            .checked_add(ps)
            .ok_or_else(|| PgError::internal("WAL entry overflow"))?;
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
                return Err(PgError::internal(format!(
                    "WAL page id {} out of 1..={}",
                    id.0, self.page_count
                )));
            }
            if !seen.insert(*id) {
                return Err(PgError::internal(format!(
                    "WAL frame contains duplicate page id {}",
                    id.0
                )));
            }
            if bytes.len() != ps {
                return Err(PgError::internal(format!(
                    "WAL page {} is {} bytes, expected {ps}",
                    id.0,
                    bytes.len()
                )));
            }
        }
        let mut buf = Vec::with_capacity(total_len);
        buf.extend_from_slice(&WAL_FRAME_MAGIC);
        buf.extend_from_slice(&entry_count.to_le_bytes());
        buf.extend_from_slice(&self.commit_seq.0.to_le_bytes());
        buf.extend_from_slice(&self.directory_root.0.to_le_bytes());
        buf.extend_from_slice(&self.page_count.to_le_bytes());
        buf.extend_from_slice(&self.feature_flags.to_le_bytes());
        buf.extend_from_slice(&payload_len.to_le_bytes());
        for (id, bytes) in &self.pages {
            buf.extend_from_slice(&id.0.to_le_bytes());
            buf.extend_from_slice(bytes);
        }
        let crc = crc32c::crc32c(&buf);
        buf.extend_from_slice(&crc.to_le_bytes());
        Ok(buf)
    }
}
