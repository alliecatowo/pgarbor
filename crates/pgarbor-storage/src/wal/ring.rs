//! Pre-allocated 4 KiB-aligned ring-buffer micro-WAL (`PGAWAL02`, amendment `storage-micro-wal-v2-ring`).
//!
//! Layout:
//! - `0x0000..0x0FFF`: Header Slot A (`WAL_V2_HEADER_LEN = 96`, zero-padded to 4 KiB).
//! - `0x1000..0x1FFF`: Header Slot B (`WAL_V2_HEADER_LEN = 96`, zero-padded to 4 KiB).
//! - `0x2000..8192 + ring_capacity`: Pre-allocated ring region (`ring_capacity % 4096 == 0`).
//!
//! Checkpoint header advancement zeroes the 4 KiB frame slot at `new_head` (followed by a
//! `sync_with(method)` barrier under `SyncMode::Full`) and then writes ONLY the inactive 4 KiB
//! header slot with a strictly bumped `wal_epoch`, updated `base_commit_seq`, and `head_offset`,
//! followed by a trailing `sync_with(method)`. No `.tmp` file creation, `rename`, `reopen`, or
//! `sync_dir` occurs.

pub use super::ring_codec::{
    align_up_4k, encode_v2_commit_frame, encode_wrap_pad_frame,
    v2_frame_len_for, validate_wal_ring_bytes, WalV2Header, WAL_ALIGN,
    WAL_V2_DEFAULT_RING_BYTES, WAL_V2_FRAME_COMMIT, WAL_V2_FRAME_CRC_LEN,
    WAL_V2_FRAME_HEADER_LEN, WAL_V2_FRAME_MAGIC, WAL_V2_FRAME_WRAP_PAD, WAL_V2_HEADER_LEN,
    WAL_V2_MAGIC, WAL_V2_MIN_RING_BYTES, WAL_V2_RING_OFFSET, WAL_V2_SLOT_A_OFFSET,
    WAL_V2_SLOT_B_OFFSET, WAL_V2_VERSION,
};
pub(crate) use super::ring_codec::read_v2_recovery;
use super::ring_codec::{
    restamp_v2_frame_epoch, slot_offset, validate_ring_capacity_internal,
    validate_v2_commit_frame_buf, write_v2_header_fields, V2FrameFields,
};
use super::{
    fold_and_apply_checkpoint, reject_encrypted, sync_wal_file_with, validate_frame_meta,
    WalCommitFrame, WalHeader, WalRecoveryReport, WalRingMeta, ENTRY_ID_LEN,
    MAX_WAL_FRAME_BYTES, WAL_CHECKPOINT_BYTES,
};
use crate::container::{Container, SyncMode};
use crate::error;
use crate::format::consts::{payload_capacity, PAGE_HEADER_LEN, PAGE_MAGIC};
use crate::format::page::{page_checksum, PageRef};
use crate::format::superblock::Superblock;
use crate::io::{parent_dir, sibling_path, FileIo, OpenMode, Vfs, WalSyncMethod};
use pgarbor_common::{CommitSeq, PageId, PgError, Result, SqlState};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub(crate) const WAL_SCRATCH_RETAIN_BYTES: usize = 4 * 1024 * 1024;

fn shrink_retain(buf: &mut Vec<u8>) {
    if buf.capacity() > WAL_SCRATCH_RETAIN_BYTES {
        buf.clear();
        buf.shrink_to(WAL_SCRATCH_RETAIN_BYTES);
    }
}

/// Pre-allocated `PGAWAL02` ring-buffer micro-WAL handle.
pub struct WalRing {
    file: Option<Box<dyn FileIo>>,
    path: PathBuf,
    header: WalV2Header,
    active_slot: usize,
    write_cursor: u64,
    active_epoch: u64,
    wrapped: bool,
    last_commit_seq: CommitSeq,
    uncheckpointed_bytes: u64,
    frames_written: u64,
    sync: SyncMode,
    sync_method: WalSyncMethod,
    poisoned: Option<String>,
    scratch: Vec<u8>,
    batch_buf1: Vec<u8>,
    batch_buf2: Vec<u8>,
}

/// Outcome of appending one frame or batch to [`WalRing`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RingAppendResult {
    Appended { last_seq: CommitSeq, wake_checkpoint: bool },
    /// Ring does not have enough contiguous or wrap room without overwriting `head_offset`.
    NeedsCheckpoint,
}

impl WalRing {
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

    /// Create a pre-allocated `PGAWAL02` ring file atomically once via `.tmp` -> `rename`.
    pub fn create(
        vfs: Arc<dyn Vfs>,
        path: &Path,
        base: WalHeader,
        ring_bytes: u64,
        sync: SyncMode,
        sync_method: WalSyncMethod,
    ) -> Result<WalRing> {
        validate_wal_ring_bytes(ring_bytes)?;
        Self::create_unchecked_min(vfs, path, base, ring_bytes, sync, sync_method)
    }

    /// Same as [`WalRing::create`] but allows smaller 4 KiB-aligned rings (`>= 8 KiB`) for tests.
    pub(crate) fn create_unchecked_min(
        vfs: Arc<dyn Vfs>,
        path: &Path,
        base: WalHeader,
        ring_bytes: u64,
        sync: SyncMode,
        sync_method: WalSyncMethod,
    ) -> Result<WalRing> {
        reject_encrypted(vfs.as_ref(), 0)?;
        validate_ring_capacity_internal(ring_bytes)?;
        let header = WalV2Header {
            db_uuid: base.db_uuid,
            page_size: base.page_size,
            ring_capacity: ring_bytes,
            wal_epoch: 1,
            base_commit_seq: base.base_commit_seq,
            base_page_generation: base.base_page_generation,
            head_offset: 0,
            tail_offset: 0,
        };
        let slot_a = header.encode_slot()?;
        let total_len = WAL_V2_RING_OFFSET + ring_bytes;
        let tmp_path = sibling_path(path, ".tmp");
        if vfs.exists(&tmp_path).unwrap_or(false) {
            let _ = vfs.remove_file(&tmp_path);
        }
        let tmp = vfs
            .open(&tmp_path, OpenMode::CreateTruncate)
            .map_err(|e| error::open_failed(&tmp_path, &e))?;
        let prep = (|| -> Result<()> {
            tmp.write_all_at(WAL_V2_SLOT_A_OFFSET, &slot_a)
                .map_err(|e| error::write_failed(&tmp_path, &e))?;
            tmp.set_len(total_len)
                .map_err(|e| error::write_failed(&tmp_path, &e))?;
            if sync == SyncMode::Full {
                sync_wal_file_with(tmp.as_ref(), &tmp_path, sync_method)?;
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
        Ok(WalRing {
            file: Some(file),
            path: path.to_path_buf(),
            header,
            active_slot: 0,
            write_cursor: 0,
            active_epoch: 1,
            wrapped: false,
            last_commit_seq: header.base_commit_seq,
            uncheckpointed_bytes: 0,
            frames_written: 0,
            sync,
            sync_method,
            poisoned: None,
            scratch: Vec::new(),
            batch_buf1: Vec::new(),
            batch_buf2: Vec::new(),
        })
    }

    /// Open an existing `PGAWAL02` ring file and recover valid frames without truncating the ring.
    pub fn open(
        vfs: Arc<dyn Vfs>,
        path: &Path,
        expected_sb: &Superblock,
        expected_page_generation: u64,
        sync: SyncMode,
        sync_method: WalSyncMethod,
    ) -> Result<(WalRing, WalRecoveryReport)> {
        reject_encrypted(vfs.as_ref(), expected_sb.feature_flags)?;
        let tmp = sibling_path(path, ".tmp");
        if vfs.exists(&tmp).unwrap_or(false) {
            let _ = vfs.remove_file(&tmp);
        }
        let file = vfs
            .open(path, OpenMode::ReadWrite)
            .map_err(|e| error::open_failed(path, &e))?;
        let (report, st) = read_v2_recovery(file.as_ref(), path, expected_sb, expected_page_generation)?;
        let frames_written = report.frames.len() as u64;
        let ring = WalRing {
            file: Some(file),
            path: path.to_path_buf(),
            header: st.header,
            active_slot: st.active_slot,
            write_cursor: st.write_cursor,
            active_epoch: st.active_epoch,
            wrapped: st.wrapped,
            last_commit_seq: st.last_commit_seq,
            uncheckpointed_bytes: st.uncheckpointed_bytes,
            frames_written,
            sync,
            sync_method,
            poisoned: None,
            scratch: Vec::new(),
            batch_buf1: Vec::new(),
            batch_buf2: Vec::new(),
        };
        Ok((ring, report))
    }

    pub fn header(&self) -> WalV2Header { self.header }
    pub fn ring_meta(&self) -> WalRingMeta { self.header.ring_meta() }
    pub fn active_epoch(&self) -> u64 { self.active_epoch }
    pub fn write_cursor(&self) -> u64 { self.write_cursor }
    pub fn last_commit_seq(&self) -> CommitSeq { self.last_commit_seq }
    pub fn frames_written(&self) -> u64 { self.frames_written }
    pub fn path(&self) -> &Path { &self.path }
    pub fn is_poisoned(&self) -> bool { self.poisoned.is_some() }
    pub fn poison_reason(&self) -> Option<&str> { self.poisoned.as_deref() }
    pub fn sync_method(&self) -> WalSyncMethod { self.sync_method }
    /// Update the live sync method used for subsequent WAL durability barriers.
    pub fn set_sync_method(&mut self, method: WalSyncMethod) { self.sync_method = method; }
    #[cfg(test)]
    pub(crate) fn batch_buf_capacities(&self) -> (usize, usize) {
        (self.batch_buf1.capacity(), self.batch_buf2.capacity())
    }
    pub fn poison(&mut self, reason: String) {
        if self.poisoned.is_none() {
            self.poisoned = Some(reason);
        }
    }

    fn wake_needed(&self) -> bool {
        let half_ring = self.header.ring_capacity / 2;
        self.uncheckpointed_bytes >= WAL_CHECKPOINT_BYTES.min(half_ring.max(WAL_ALIGN))
    }

    fn can_fit(&self, frame_len: u64) -> Option<bool> {
        if self.wrapped {
            if frame_len <= self.header.head_offset.saturating_sub(self.write_cursor) {
                Some(false)
            } else {
                None
            }
        } else {
            let tail_avail = self
                .header
                .ring_capacity
                .saturating_sub(self.write_cursor)
                .saturating_sub(WAL_ALIGN);
            if frame_len <= tail_avail {
                Some(false)
            } else if self.header.head_offset > 0 && frame_len <= self.header.head_offset {
                Some(true)
            } else {
                None
            }
        }
    }

    /// Encode one `WalCommitFrame` for the current epoch and append it with wrap protection.
    pub fn append_commit(&mut self, frame: &WalCommitFrame) -> Result<bool> {
        self.check_healthy()?;
        if frame.commit_seq <= self.last_commit_seq {
            return Err(PgError::internal(format!(
                "WAL commit_seq {} must be strictly greater than {}",
                frame.commit_seq.0, self.last_commit_seq.0
            )));
        }
        let encoded = encode_v2_commit_frame(frame, self.header.page_size, self.active_epoch)?;
        match self.append_encoded_batch(&mut [(frame.commit_seq, encoded)])? {
            (1, RingAppendResult::Appended { wake_checkpoint, .. }) => Ok(wake_checkpoint),
            _ => Err(PgError::new(
                SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                "PGAWAL02 ring buffer is full; checkpoint required before appending",
            )),
        }
    }

    /// Zero-allocation fast path encoding dirty pages directly into `self.scratch`.
    pub(crate) fn append_dirty_pages<S: std::hash::BuildHasher>(
        &mut self,
        commit_seq: CommitSeq,
        directory_root: PageId,
        page_count: u64,
        feature_flags: u64,
        dirty: &HashMap<u64, PageRef, S>,
    ) -> Result<RingAppendResult> {
        self.check_healthy()?;
        if commit_seq <= self.last_commit_seq {
            return Ok(RingAppendResult::NeedsCheckpoint);
        }
        validate_frame_meta(commit_seq, directory_root, page_count, feature_flags)?;
        let ps_u32 = self.header.page_size;
        let ps = ps_u32 as usize;
        let cap = payload_capacity(ps_u32);
        let entry_count = u32::try_from(dirty.len())
            .map_err(|_| PgError::internal("WAL frame has more than u32::MAX pages"))?;
        let Some(padded_len) = v2_frame_len_for(ps_u32, dirty.len()) else {
            return Ok(RingAppendResult::NeedsCheckpoint);
        };
        if padded_len > MAX_WAL_FRAME_BYTES {
            return Ok(RingAppendResult::NeedsCheckpoint);
        }
        let Some(needs_wrap) = self.can_fit(padded_len) else {
            return Ok(RingAppendResult::NeedsCheckpoint);
        };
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
        let payload_len = (entry_count as u64) * (ENTRY_ID_LEN as u64 + u64::from(ps_u32));
        let frame_usize = usize::try_from(padded_len).map_err(|_| PgError::internal("WAL frame too large"))?;
        let wrap_epoch = self.active_epoch;
        let commit_epoch = if needs_wrap {
            wrap_epoch.checked_add(1).ok_or_else(|| PgError::internal("wal_epoch overflow"))?
        } else {
            wrap_epoch
        };

        let buf = &mut self.scratch;
        if buf.len() < frame_usize {
            buf.resize(frame_usize, 0);
        }
        write_v2_header_fields(
            buf,
            &V2FrameFields {
                frame_kind: WAL_V2_FRAME_COMMIT,
                wal_epoch: commit_epoch,
                commit_seq,
                directory_root,
                page_count,
                feature_flags,
                entry_count,
                payload_len,
                padded_len,
            },
        );
        buf[52..56].fill(0);
        let mut pos = WAL_V2_FRAME_HEADER_LEN;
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
            let pay_end = PAGE_HEADER_LEN + page.payload.len();
            slot[PAGE_HEADER_LEN..pay_end].copy_from_slice(&page.payload);
            slot[pay_end..].fill(0);
            pos += ENTRY_ID_LEN + ps;
        }
        let f_crc = crc32c::crc32c(&buf[..pos]);
        buf[pos..pos + WAL_V2_FRAME_CRC_LEN].copy_from_slice(&f_crc.to_le_bytes());
        buf[pos + WAL_V2_FRAME_CRC_LEN..frame_usize].fill(0);

        let file = self.file.as_deref().ok_or_else(|| {
            PgError::internal(format!("micro-WAL \"{}\" handle is closed", self.path.display()))
        })?;
        let write_res = if needs_wrap {
            let wrap_pad = encode_wrap_pad_frame(wrap_epoch, self.last_commit_seq);
            file.write_all_at(WAL_V2_RING_OFFSET + self.write_cursor, &wrap_pad)
                .map_err(|e| ("WAL WrapPad write failed", error::write_failed(&self.path, &e)))
                .and_then(|()| {
                    file.write_all_at(WAL_V2_RING_OFFSET, &buf[..frame_usize])
                        .map_err(|e| ("WAL wrapped append write failed", error::write_failed(&self.path, &e)))
                })
                .map(|()| padded_len)
        } else {
            file.write_all_at(WAL_V2_RING_OFFSET + self.write_cursor, &buf[..frame_usize])
                .map_err(|e| ("WAL append write failed", error::write_failed(&self.path, &e)))
                .map(|()| self.write_cursor + padded_len)
        };
        shrink_retain(&mut self.scratch);
        let next_cursor = match write_res {
            Ok(c) => c,
            Err((ctx, err)) => {
                self.poisoned = Some(format!("{ctx}: {}", err.message));
                return Err(err);
            }
        };
        if self.sync == SyncMode::Full
            && let Err(e) = sync_wal_file_with(file, &self.path, self.sync_method)
        {
            self.poisoned = Some(format!("sync after WAL append failed: {}", e.message));
            return Err(e);
        }
        if needs_wrap {
            self.active_epoch = commit_epoch;
            self.wrapped = true;
        }
        self.write_cursor = next_cursor;
        self.last_commit_seq = commit_seq;
        self.uncheckpointed_bytes = self.uncheckpointed_bytes.saturating_add(padded_len);
        self.frames_written = self.frames_written.saturating_add(1);
        pgarbor_common::iocounts::note(|c| {
            c.wal_records += 1;
            c.wal_bytes += padded_len;
        });
        Ok(RingAppendResult::Appended {
            last_seq: commit_seq,
            wake_checkpoint: self.wake_needed(),
        })
    }

    /// Append a batch of pre-encoded `PGW2` commit frames in 1 contiguous `write_all_at`
    /// (2 if wrapping) + 1 `sync_with(method)`. Returns `(frames_accepted, outcome)`.
    pub(crate) fn append_encoded_batch(
        &mut self,
        batch: &mut [(CommitSeq, Vec<u8>)],
    ) -> Result<(usize, RingAppendResult)> {
        self.check_healthy()?;
        if batch.is_empty() {
            return Ok((
                0,
                RingAppendResult::Appended {
                    last_seq: self.last_commit_seq,
                    wake_checkpoint: self.wake_needed(),
                },
            ));
        }
        let start_cursor = self.write_cursor;
        let mut cursor = self.write_cursor;
        let mut epoch = self.active_epoch;
        let mut wrapped = self.wrapped;
        let mut last_seq = self.last_commit_seq;
        let mut added_bytes = 0u64;
        let mut did_wrap = false;
        let mut accepted = 0usize;

        self.batch_buf1.clear();
        self.batch_buf2.clear();
        let page_size = self.header.page_size;
        let res = (|| -> Result<(usize, RingAppendResult)> {
            for (seq, frame_buf) in batch.iter_mut() {
                let crc_off = validate_v2_commit_frame_buf(frame_buf, *seq, page_size)?;
                let flen = frame_buf.len() as u64;
                if *seq <= last_seq {
                    return Err(PgError::internal(format!(
                        "WAL commit_seq {} must be strictly greater than {}",
                        seq.0, last_seq.0
                    )));
                }
                let needs_wrap = if wrapped {
                    if flen <= self.header.head_offset.saturating_sub(cursor) {
                        false
                    } else {
                        break;
                    }
                } else {
                    let tail_avail = self
                        .header
                        .ring_capacity
                        .saturating_sub(cursor)
                        .saturating_sub(WAL_ALIGN);
                    if flen <= tail_avail {
                        false
                    } else if self.header.head_offset > 0 && flen <= self.header.head_offset {
                        true
                    } else {
                        break;
                    }
                };
                if needs_wrap {
                    let wrap_pad = encode_wrap_pad_frame(epoch, last_seq);
                    self.batch_buf1.extend_from_slice(&wrap_pad);
                    epoch = epoch.checked_add(1).ok_or_else(|| PgError::internal("wal_epoch overflow"))?;
                    cursor = 0;
                    wrapped = true;
                    did_wrap = true;
                }
                restamp_v2_frame_epoch(frame_buf, crc_off, epoch);
                if did_wrap {
                    self.batch_buf2.extend_from_slice(frame_buf);
                } else {
                    self.batch_buf1.extend_from_slice(frame_buf);
                }
                cursor += flen;
                added_bytes = added_bytes.saturating_add(flen);
                last_seq = *seq;
                accepted += 1;
            }

            if accepted == 0 {
                return Ok((0, RingAppendResult::NeedsCheckpoint));
            }

            let file = self.file.as_deref().ok_or_else(|| {
                PgError::internal(format!("micro-WAL \"{}\" handle is closed", self.path.display()))
            })?;
            let write_res = if !self.batch_buf1.is_empty() {
                file.write_all_at(WAL_V2_RING_OFFSET + start_cursor, &self.batch_buf1)
                    .map_err(|e| ("WAL batch write failed", error::write_failed(&self.path, &e)))
            } else {
                Ok(())
            }
            .and_then(|()| {
                if !self.batch_buf2.is_empty() {
                    file.write_all_at(WAL_V2_RING_OFFSET, &self.batch_buf2)
                        .map_err(|e| ("WAL wrapped batch write failed", error::write_failed(&self.path, &e)))
                } else {
                    Ok(())
                }
            });
            if let Err((ctx, err)) = write_res {
                self.poisoned = Some(format!("{ctx}: {}", err.message));
                return Err(err);
            }
            if self.sync == SyncMode::Full
                && let Err(e) = sync_wal_file_with(file, &self.path, self.sync_method)
            {
                self.poisoned = Some(format!("sync after WAL batch write failed: {}", e.message));
                return Err(e);
            }
            self.write_cursor = cursor;
            self.active_epoch = epoch;
            self.wrapped = wrapped;
            self.last_commit_seq = last_seq;
            self.uncheckpointed_bytes = self.uncheckpointed_bytes.saturating_add(added_bytes);
            self.frames_written = self.frames_written.saturating_add(accepted as u64);
            pgarbor_common::iocounts::note(|c| {
                c.wal_records += accepted as u64;
                c.wal_bytes += added_bytes;
            });
            Ok((
                accepted,
                RingAppendResult::Appended {
                    last_seq,
                    wake_checkpoint: self.wake_needed(),
                },
            ))
        })();
        shrink_retain(&mut self.batch_buf1);
        shrink_retain(&mut self.batch_buf2);
        res
    }

    /// Zero-rename checkpoint header advance: zeroes the 4 KiB frame slot at `new_head` (with a
    /// `sync_with(method)` barrier under `SyncMode::Full`) and then writes the inactive 4 KiB
    /// header slot with `new_epoch = max(header.wal_epoch, active_epoch) + 1`, `base_commit_seq`,
    /// and `head_offset`, followed by a trailing `sync_with(method)`. No `.tmp`, `rename`,
    /// `reopen`, or `sync_dir`.
    pub fn advance_header(
        &mut self,
        base_commit_seq: CommitSeq,
        base_page_generation: u64,
        new_head: u64,
    ) -> Result<()> {
        self.check_healthy()?;
        if !new_head.is_multiple_of(WAL_ALIGN) || new_head >= self.header.ring_capacity {
            return Err(PgError::internal(format!(
                "invalid new head_offset {new_head} for ring_capacity {}",
                self.header.ring_capacity
            )));
        }
        let next_epoch = self
            .header
            .wal_epoch
            .max(self.active_epoch)
            .checked_add(1)
            .ok_or_else(|| PgError::internal("PGAWAL02 wal_epoch overflow"))?;
        let new_header = WalV2Header {
            db_uuid: self.header.db_uuid,
            page_size: self.header.page_size,
            ring_capacity: self.header.ring_capacity,
            wal_epoch: next_epoch,
            base_commit_seq,
            base_page_generation,
            head_offset: new_head,
            tail_offset: new_head,
        };
        let slot_bytes = new_header.encode_slot()?;
        let next_slot = 1 - self.active_slot;
        let file = self.file.as_deref().ok_or_else(|| {
            PgError::internal(format!("micro-WAL \"{}\" handle is closed", self.path.display()))
        })?;
        // Zero the 4 KiB frame header slot at `new_head` before flipping the ping-pong header
        // slot so a stale prior-epoch frame cannot linger and mask a bit-flip at `head_offset`.
        static ZERO_FRAME_SLOT: [u8; WAL_ALIGN as usize] = [0u8; WAL_ALIGN as usize];
        if let Err(e) = file.write_all_at(WAL_V2_RING_OFFSET + new_head, &ZERO_FRAME_SLOT) {
            let err = error::write_failed(&self.path, &e);
            self.poisoned = Some(format!("WAL new_head zeroing write failed: {}", err.message));
            return Err(err);
        }
        // Barrier under SyncMode::Full so power-loss reordering cannot persist the flipped
        // header slot before the zeroed frame slot at `new_head`.
        if self.sync == SyncMode::Full
            && let Err(e) = sync_wal_file_with(file, &self.path, self.sync_method)
        {
            self.poisoned = Some(format!("WAL new_head zeroing sync failed: {}", e.message));
            return Err(e);
        }
        if let Err(e) = file.write_all_at(slot_offset(next_slot), &slot_bytes) {
            let err = error::write_failed(&self.path, &e);
            self.poisoned = Some(format!("WAL header slot advance write failed: {}", err.message));
            return Err(err);
        }
        if self.sync == SyncMode::Full
            && let Err(e) = sync_wal_file_with(file, &self.path, self.sync_method)
        {
            self.poisoned = Some(format!("WAL header slot advance sync failed: {}", e.message));
            return Err(e);
        }
        self.header = new_header;
        self.active_slot = next_slot;
        self.write_cursor = new_head;
        self.active_epoch = next_epoch;
        self.wrapped = false;
        self.last_commit_seq = base_commit_seq;
        self.uncheckpointed_bytes = 0;
        self.frames_written = 0;
        Ok(())
    }

    /// Reset after a full checkpoint or CoW commit, advancing `head_offset` cleanly via ping-pong slot.
    pub fn reset(&mut self, base_commit_seq: CommitSeq, base_page_generation: u64) -> Result<()> {
        let new_head = if self.write_cursor.saturating_add(WAL_ALIGN * 2) <= self.header.ring_capacity {
            self.write_cursor
        } else {
            0
        };
        self.advance_header(base_commit_seq, base_page_generation, new_head)
    }

    /// Fold all valid un-checkpointed `PGAWAL02` frames into `container` and advance header slot.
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
        let (report, _) = read_v2_recovery(self.file_ref()?, &self.path, &sb, page_generation)?;
        if report.frames.is_empty() {
            if report.truncated_tail || self.header.base_commit_seq != sb.commit_seq {
                self.reset(sb.commit_seq, page_generation)?;
            }
            return Ok(None);
        }
        let new_seq = fold_and_apply_checkpoint(container, &st, &report.frames)?;
        self.reset(new_seq, page_generation)?;
        Ok(Some(new_seq))
    }
}
