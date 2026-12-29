//! Sequential CRC32C-framed micro-WAL sidecar (`PGAWAL01`, amendment `storage-micro-wal`).
//!
//! Each committed page delta is encoded into one contiguous frame and written with **1 sequential
//! `write_all_at` + 1 `sync_data()`** under [`SyncMode::Full`] (vs 2 flushes in CoW superblock
//! commits). Committed frames recover cleanly across torn/corrupt tails via [`read_valid_frames`]
//! and fold back into a [`Container`] via [`MicroWal::checkpoint_into`].
//! Zero `unsafe` code, zero new dependencies, `wasm32-unknown-unknown` clean.

use crate::container::handle::ContainerState;
use crate::container::{Container, SyncMode};
use crate::error;
use crate::format::consts::{is_valid_page_size, FEATURE_REQUIRED_MASK, KNOWN_FEATURES};
use crate::format::page::decode_page;
use crate::format::superblock::Superblock;
use crate::io::{parent_dir, FileIo, OpenMode, Vfs};
use pgarbor_common::{CommitSeq, DatabaseUuid, PageId, PgError, Result};
use std::collections::BTreeMap;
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
const ENTRY_ID_LEN: usize = 8;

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
        let total_len = WAL_FRAME_HEADER_LEN
            .checked_add(usize::try_from(payload_len).map_err(|_| PgError::internal("WAL frame too large"))?)
            .and_then(|n| n.checked_add(WAL_FRAME_CRC_LEN))
            .ok_or_else(|| PgError::internal("WAL frame size overflow"))?;
        for (id, bytes) in &self.pages {
            if id.is_none() || id.0 > self.page_count {
                return Err(PgError::internal(format!("WAL page id {} out of 1..={}", id.0, self.page_count)));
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
}

/// Append-only sequential micro-WAL handle.
pub struct MicroWal {
    file: Box<dyn FileIo>,
    path: PathBuf,
    header: WalHeader,
    write_offset: u64,
    last_commit_seq: CommitSeq,
    sync: SyncMode,
    frames_written: u64,
}

impl MicroWal {
    /// Create or truncate a micro-WAL file, write its CRC32C header, and sync according to `sync`.
    pub fn create(vfs: &dyn Vfs, path: &Path, header: WalHeader, sync: SyncMode) -> Result<MicroWal> {
        let encoded = header.encode()?;
        let file = vfs.open(path, OpenMode::CreateTruncate).map_err(|e| error::open_failed(path, &e))?;
        file.write_all_at(0, &encoded).map_err(|e| error::write_failed(path, &e))?;
        if sync == SyncMode::Full {
            sync_wal_file(file.as_ref(), path)?;
            let dir = parent_dir(path);
            vfs.sync_dir(&dir).map_err(|e| error::fsync_failed(&dir, &e))?;
        }
        Ok(MicroWal {
            file, path: path.to_path_buf(), header,
            write_offset: WAL_HEADER_LEN as u64, last_commit_seq: header.base_commit_seq,
            sync, frames_written: 0,
        })
    }

    /// Open an existing micro-WAL file, validate against `(expected_sb, expected_page_generation)`,
    /// recover valid monotonic frames, and truncate any torn/corrupt tail.
    pub fn open(
        vfs: &dyn Vfs, path: &Path, expected_sb: &Superblock, expected_page_generation: u64, sync: SyncMode,
    ) -> Result<(MicroWal, WalRecoveryReport)> {
        let file = vfs.open(path, OpenMode::ReadWrite).map_err(|e| error::open_failed(path, &e))?;
        let report = read_valid_frames(file.as_ref(), path, expected_sb, expected_page_generation)?;
        if report.truncated_tail && report.valid_bytes < report.file_bytes {
            file.set_len(report.valid_bytes).map_err(|e| error::write_failed(path, &e))?;
            if sync == SyncMode::Full { sync_wal_file(file.as_ref(), path)?; }
        }
        let last_commit_seq = report.frames.last().map_or(expected_sb.commit_seq, |f| f.commit_seq);
        let wal = MicroWal {
            file, path: path.to_path_buf(), header: report.header,
            write_offset: report.valid_bytes, last_commit_seq, sync,
            frames_written: report.frames.len() as u64,
        };
        Ok((wal, report))
    }

    pub fn header(&self) -> WalHeader { self.header }
    pub fn last_commit_seq(&self) -> CommitSeq { self.last_commit_seq }
    pub fn write_offset(&self) -> u64 { self.write_offset }
    pub fn frames_written(&self) -> u64 { self.frames_written }
    pub fn path(&self) -> &Path { &self.path }

    /// Append one commit frame in **1 sequential `write_all_at` + 1 `sync_data()`** (`SyncMode::Full`).
    pub fn append_commit(&mut self, frame: &WalCommitFrame) -> Result<u64> {
        if frame.commit_seq <= self.last_commit_seq {
            return Err(PgError::internal(format!(
                "WAL commit_seq {} must be strictly greater than {}", frame.commit_seq.0, self.last_commit_seq.0
            )));
        }
        let encoded = frame.encode(self.header.page_size)?;
        let next_offset = self.write_offset.checked_add(encoded.len() as u64)
            .ok_or_else(|| PgError::internal("WAL file offset overflow"))?;
        self.file.write_all_at(self.write_offset, &encoded).map_err(|e| error::write_failed(&self.path, &e))?;
        if self.sync == SyncMode::Full { sync_wal_file(self.file.as_ref(), &self.path)?; }
        self.write_offset = next_offset;
        self.last_commit_seq = frame.commit_seq;
        self.frames_written = self.frames_written.saturating_add(1);
        Ok(next_offset)
    }

    /// Rewrite the WAL header with updated base metadata and truncate back to `WAL_HEADER_LEN`.
    pub fn reset(&mut self, base_commit_seq: CommitSeq, base_page_generation: u64) -> Result<()> {
        let new_header = WalHeader {
            db_uuid: self.header.db_uuid, page_size: self.header.page_size,
            base_commit_seq, base_page_generation,
        };
        let encoded = new_header.encode()?;
        self.file.set_len(WAL_HEADER_LEN as u64).map_err(|e| error::write_failed(&self.path, &e))?;
        self.file.write_all_at(0, &encoded).map_err(|e| error::write_failed(&self.path, &e))?;
        if self.sync == SyncMode::Full { sync_wal_file(self.file.as_ref(), &self.path)?; }
        self.header = new_header;
        self.write_offset = WAL_HEADER_LEN as u64;
        self.last_commit_seq = base_commit_seq;
        self.frames_written = 0;
        Ok(())
    }

    /// Fold all valid un-checkpointed frames into `container` as one CoW superblock transition,
    /// then reset/truncate the WAL. Returns `Ok(Some(new_seq))` if any frame was applied.
    pub fn checkpoint_into(&mut self, container: &Container, page_generation: u64) -> Result<Option<CommitSeq>> {
        container.inner.check_writable()?;
        let _writer = container.inner.writer.lock().unwrap_or_else(|e| e.into_inner());
        let _slot_sync = container.inner.slot_sync.lock().unwrap_or_else(|e| e.into_inner());
        container.inner.check_writable()?;

        let st = container.inner.current();
        let sb = st.sb;
        let report = read_valid_frames(self.file.as_ref(), &self.path, &sb, page_generation)?;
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
                folded.insert(*id, bytes.clone());
            }
        }
        if last.page_count < sb.page_count {
            return Err(error::corrupt(format!(
                "WAL checkpoint shrinks page_count from {} to {}", sb.page_count, last.page_count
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
        let next_slot = 1 - st.slot;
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
    let (mut out, mut pos) = (Vec::with_capacity(entry_count as usize), 0usize);
    for _ in 0..entry_count {
        let id = PageId(read_u64(payload, pos).map_err(|e| e.message.clone())?);
        if id.is_none() || id.0 > page_count {
            return Err(format!("page id {} out of range 1..={page_count}", id.0));
        }
        let img = payload.get(pos + ENTRY_ID_LEN..pos + entry_len)
            .ok_or_else(|| "truncated page entry".to_string())?;
        out.push((id, img.to_vec()));
        pos += entry_len;
    }
    Ok(out)
}

fn validate_frame_meta(commit_seq: CommitSeq, directory_root: PageId, page_count: u64, feature_flags: u64) -> Result<()> {
    if commit_seq.0 == 0 || commit_seq.0 == u64::MAX {
        return Err(PgError::internal(format!("invalid WAL commit_seq {}", commit_seq.0)));
    }
    if directory_root.0 > page_count {
        return Err(PgError::internal(format!("WAL directory_root {} beyond page_count {page_count}", directory_root.0)));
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
mod tests {
    use super::*;
    use crate::container::{CreateOptions, OpenOptions};
    use crate::format::consts::{PageKind, FEATURE_ROW_PLACEMENT};
    use crate::format::page::{encode_page, Page};
    use crate::io::{LockMode, MemVfs};
    use pgarbor_common::KvRead;
    use std::io;
    use std::sync::atomic::AtomicU64;

    #[derive(Debug)]
    struct CountingVfs { inner: MemVfs, writes: Arc<AtomicU64>, syncs: Arc<AtomicU64> }
    #[derive(Debug)]
    struct CountingFile { inner: Box<dyn FileIo>, writes: Arc<AtomicU64>, syncs: Arc<AtomicU64> }

    impl FileIo for CountingFile {
        fn identity(&self) -> io::Result<(u64, u64)> { self.inner.identity() }
        fn read_at(&self, off: u64, buf: &mut [u8]) -> io::Result<usize> { self.inner.read_at(off, buf) }
        fn write_at(&self, off: u64, buf: &[u8]) -> io::Result<usize> { self.writes.fetch_add(1, Ordering::Relaxed); self.inner.write_at(off, buf) }
        fn sync_data(&self) -> io::Result<()> { self.syncs.fetch_add(1, Ordering::Relaxed); self.inner.sync_data() }
        fn sync_barrier(&self) -> io::Result<()> { self.syncs.fetch_add(1, Ordering::Relaxed); self.inner.sync_barrier() }
        fn sync_all(&self) -> io::Result<()> { self.inner.sync_all() }
        fn len(&self) -> io::Result<u64> { self.inner.len() }
        fn set_len(&self, len: u64) -> io::Result<()> { self.inner.set_len(len) }
        fn try_lock(&self, mode: LockMode) -> io::Result<()> { self.inner.try_lock(mode) }
        fn unlock(&self) -> io::Result<()> { self.inner.unlock() }
    }
    impl Vfs for CountingVfs {
        fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Box<dyn FileIo>> {
            Ok(Box::new(CountingFile { inner: self.inner.open(path, mode)?, writes: Arc::clone(&self.writes), syncs: Arc::clone(&self.syncs) }))
        }
        fn exists(&self, path: &Path) -> io::Result<bool> { self.inner.exists(path) }
        fn rename(&self, from: &Path, to: &Path) -> io::Result<()> { self.inner.rename(from, to) }
        fn remove_file(&self, path: &Path) -> io::Result<()> { self.inner.remove_file(path) }
        fn sync_dir(&self, dir: &Path) -> io::Result<()> { self.inner.sync_dir(dir) }
    }

    fn sample_sb() -> Superblock { Superblock::new_empty(4096, DatabaseUuid([0x42; 16]), 1_700_000_000_000) }
    fn sample_hdr(sb: &Superblock, page_gen: u64) -> WalHeader {
        WalHeader { db_uuid: sb.db_uuid, page_size: sb.page_size, base_commit_seq: sb.commit_seq, base_page_generation: page_gen }
    }
    fn frame(seq: u64, pid: u64, fill: u8) -> WalCommitFrame {
        let p = Page { id: PageId(pid), kind: PageKind::Leaf, commit_seq: CommitSeq(seq), payload: vec![fill; 16] };
        WalCommitFrame {
            commit_seq: CommitSeq(seq), directory_root: PageId(pid), page_count: pid,
            feature_flags: FEATURE_ROW_PLACEMENT, pages: vec![(PageId(pid), encode_page(4096, &p).unwrap())],
        }
    }

    #[test]
    fn header_and_multi_commit_replay() {
        let (vfs, sb, path) = (MemVfs::new(), sample_sb(), Path::new("/multi.wal"));
        let mut wal = MicroWal::create(&vfs, path, sample_hdr(&sb, 3), SyncMode::Full).unwrap();
        for s in 2..=4u64 { wal.append_commit(&frame(s, s - 1, s as u8)).unwrap(); }
        assert_eq!((wal.frames_written(), wal.last_commit_seq()), (3, CommitSeq(4)));
        drop(wal);
        let (wal2, report) = MicroWal::open(&vfs, path, &sb, 3, SyncMode::Full).unwrap();
        assert!(!report.truncated_tail);
        assert_eq!(report.frames.iter().map(|f| f.commit_seq.0).collect::<Vec<_>>(), vec![2, 3, 4]);
        assert_eq!(wal2.write_offset(), report.file_bytes);
    }

    #[test]
    fn torn_mid_frame_tail_recovery_and_truncate() {
        let (vfs, sb, path) = (MemVfs::new(), sample_sb(), Path::new("/torn.wal"));
        let mut wal = MicroWal::create(&vfs, path, sample_hdr(&sb, 0), SyncMode::Off).unwrap();
        let end1 = wal.append_commit(&frame(2, 1, 0xAA)).unwrap();
        let end2 = wal.append_commit(&frame(3, 2, 0xBB)).unwrap();
        drop(wal);
        vfs.open(path, OpenMode::ReadWrite).unwrap().set_len(end1 + (end2 - end1) / 2).unwrap();
        let (wal2, report) = MicroWal::open(&vfs, path, &sb, 0, SyncMode::Off).unwrap();
        assert!(report.truncated_tail && report.frames.len() == 1 && report.frames[0].commit_seq == CommitSeq(2));
        assert_eq!((report.valid_bytes, wal2.write_offset(), vfs.read_bytes(path).unwrap().len() as u64), (end1, end1, end1));
    }

    #[test]
    fn bit_flip_crc32c_rejected() {
        let (vfs, sb, path) = (MemVfs::new(), sample_sb(), Path::new("/flip.wal"));
        let mut wal = MicroWal::create(&vfs, path, sample_hdr(&sb, 0), SyncMode::Off).unwrap();
        let end1 = wal.append_commit(&frame(2, 1, 0x11)).unwrap();
        wal.append_commit(&frame(3, 2, 0x22)).unwrap();
        drop(wal);
        let mut bytes = vfs.read_bytes(path).unwrap();
        bytes[end1 as usize + 60] ^= 0x01;
        vfs.open(path, OpenMode::ReadWrite).unwrap().write_all_at(0, &bytes).unwrap();
        let (_, report) = MicroWal::open(&vfs, path, &sb, 0, SyncMode::Off).unwrap();
        assert!(report.truncated_tail && report.frames.len() == 1);
        assert!(report.stop_reason.unwrap().contains("CRC32C mismatch"));
    }

    #[test]
    fn wrong_uuid_and_stale_generation_rejected() {
        let (vfs, sb, path) = (MemVfs::new(), sample_sb(), Path::new("/id.wal"));
        MicroWal::create(&vfs, path, sample_hdr(&sb, 5), SyncMode::Off).unwrap();
        let mut wrong_uuid = sb; wrong_uuid.db_uuid = DatabaseUuid([0x99; 16]);
        assert!(MicroWal::open(&vfs, path, &wrong_uuid, 5, SyncMode::Off).err().unwrap().message.contains("db_uuid"));
        assert!(MicroWal::open(&vfs, path, &sb, 6, SyncMode::Off).err().unwrap().message.contains("page_generation"));
    }

    #[test]
    fn non_monotonic_commit_seq_rejected() {
        let (vfs, sb, path) = (MemVfs::new(), sample_sb(), Path::new("/mono.wal"));
        let mut wal = MicroWal::create(&vfs, path, sample_hdr(&sb, 0), SyncMode::Off).unwrap();
        wal.append_commit(&frame(5, 1, 1)).unwrap();
        assert!(wal.append_commit(&frame(5, 1, 1)).is_err());
        let bad = frame(4, 1, 2).encode(4096).unwrap();
        wal.file.write_all_at(wal.write_offset, &bad).unwrap();
        drop(wal);
        let (_, report) = MicroWal::open(&vfs, path, &sb, 0, SyncMode::Off).unwrap();
        assert!(report.truncated_tail && report.frames.len() == 1);
        assert!(report.stop_reason.unwrap().contains("non-monotonic"));
    }

    #[test]
    fn checkpoint_folds_frames_into_container_and_resets_wal() {
        let (mem, db_path, wal_path) = (Arc::new(MemVfs::new()), Path::new("/ckpt.pga"), Path::new("/ckpt.pga.wal"));
        let c = Container::create_with(mem.clone(), db_path, &CreateOptions { page_size: 4096, sync: SyncMode::Full, ..Default::default() }).unwrap();
        let (base_sb, scratch) = (c.superblock(), Arc::new(MemVfs::new()));
        let sc = Container::create_with(scratch, Path::new("/s.pga"), &CreateOptions { page_size: 4096, sync: SyncMode::Off, ..Default::default() }).unwrap();
        let mut w = sc.begin_write().unwrap();
        let dir = w.put(w.directory_root(), b"wal_key", b"wal_val").unwrap().root;
        w.set_directory_root(dir);
        let next_seq = w.commit().unwrap();
        let sc_sb = sc.superblock();
        let pages = (1..=sc_sb.page_count).map(|pid| (PageId(pid), sc.inner.current().pager.read_raw(PageId(pid)).unwrap())).collect();
        let mut wal = MicroWal::create(mem.as_ref(), wal_path, sample_hdr(&base_sb, 1), SyncMode::Full).unwrap();
        wal.append_commit(&WalCommitFrame {
            commit_seq: next_seq, directory_root: sc_sb.directory_root,
            page_count: sc_sb.page_count, feature_flags: sc_sb.feature_flags, pages,
        }).unwrap();
        assert_eq!(wal.checkpoint_into(&c, 1).unwrap(), Some(next_seq));
        assert_eq!((c.commit_seq(), wal.write_offset(), wal.header().base_commit_seq), (next_seq, WAL_HEADER_LEN as u64, next_seq));
        assert_eq!(c.snapshot().directory().get(b"wal_key").unwrap(), Some(b"wal_val".to_vec()));
        c.close().unwrap();
        let reopened = Container::open_with(mem, db_path, &OpenOptions { read_only: true, ..Default::default() }).unwrap();
        assert_eq!(reopened.snapshot().directory().get(b"wal_key").unwrap(), Some(b"wal_val".to_vec()));
    }

    #[test]
    fn durable_commit_sync_count_one_flush_wal_vs_two_flush_cow() {
        let (ww, ws) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
        let wal_vfs = CountingVfs { inner: MemVfs::new(), writes: Arc::clone(&ww), syncs: Arc::clone(&ws) };
        let sb = sample_sb();
        let mut wal = MicroWal::create(&wal_vfs, Path::new("/bench.wal"), sample_hdr(&sb, 0), SyncMode::Full).unwrap();
        (ww.store(0, Ordering::Relaxed), ws.store(0, Ordering::Relaxed));
        for s in 2..=11u64 { wal.append_commit(&frame(s, 1, s as u8)).unwrap(); }
        assert_eq!((ww.load(Ordering::Relaxed), ws.load(Ordering::Relaxed)), (10, 10));
        let (cw, cs) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
        let cow_vfs = Arc::new(CountingVfs { inner: MemVfs::new(), writes: Arc::clone(&cw), syncs: Arc::clone(&cs) });
        let c = Container::create_with(cow_vfs, Path::new("/bench.pga"), &CreateOptions { page_size: 4096, sync: SyncMode::Full, ..Default::default() }).unwrap();
        (cw.store(0, Ordering::Relaxed), cs.store(0, Ordering::Relaxed));
        for i in 0..10u32 {
            let mut w = c.begin_write().unwrap();
            let d = w.put(w.directory_root(), format!("k{i}").as_bytes(), b"v").unwrap().root;
            w.set_directory_root(d); w.commit().unwrap();
        }
        assert_eq!(cs.load(Ordering::Relaxed), 20, "2 flushes (sync_barrier + sync_data) per CoW commit");
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn os_single_client_durable_commit_timing_note() {
        let dir = tempfile::tempdir().unwrap();
        let (db_path, wal_path) = (dir.path().join("timing.pga"), dir.path().join("timing.pga.wal"));
        let c = Container::create(&db_path, &CreateOptions { page_size: 4096, sync: SyncMode::Full, ..Default::default() }).unwrap();
        let mut wal = MicroWal::create(&crate::io::OsVfs, &wal_path, sample_hdr(&c.superblock(), 0), SyncMode::Full).unwrap();
        let n = 10u64;
        let t_wal = std::time::Instant::now();
        for s in 2..=1 + n { wal.append_commit(&frame(s, 1, s as u8)).unwrap(); }
        let wal_ms = t_wal.elapsed().as_secs_f64() * 1000.0;
        let t_cow = std::time::Instant::now();
        for i in 0..n {
            let mut w = c.begin_write().unwrap();
            let d = w.put(w.directory_root(), format!("k{i}").as_bytes(), b"v").unwrap().root;
            w.set_directory_root(d); w.commit().unwrap();
        }
        let cow_ms = t_cow.elapsed().as_secs_f64() * 1000.0;
        // Disclosure: both runs used SyncMode::Full (OsFile::sync_data -> fdatasync/F_FULLFSYNC).
        eprintln!("micro-WAL timing (SyncMode::Full, n={n}): WAL 1-flush={wal_ms:.2}ms, CoW 2-flush={cow_ms:.2}ms");
        assert_eq!(wal.frames_written(), n);
    }

    #[test]
    fn checkpoint_rejects_in_place_overwrite_and_shrinking_page_count() {
        let (mem, db_path, wal_path) = (Arc::new(MemVfs::new()), Path::new("/cow.pga"), Path::new("/cow.pga.wal"));
        let c = Container::create_with(mem.clone(), db_path, &CreateOptions { page_size: 4096, sync: SyncMode::Off, ..Default::default() }).unwrap();
        let mut w = c.begin_write().unwrap();
        let dir = w.put(w.directory_root(), b"k", b"v").unwrap().root;
        w.set_directory_root(dir);
        let seq1 = w.commit().unwrap();
        let base_sb = c.superblock();
        assert!(base_sb.page_count >= 1);

        // Overwriting an existing page id (<= sb.page_count) must be rejected before write_pages.
        let mut wal = MicroWal::create(mem.as_ref(), wal_path, sample_hdr(&base_sb, 1), SyncMode::Off).unwrap();
        let p = Page { id: PageId(1), kind: PageKind::Leaf, commit_seq: CommitSeq(seq1.0 + 1), payload: vec![0xAA; 16] };
        wal.append_commit(&WalCommitFrame {
            commit_seq: CommitSeq(seq1.0 + 1), directory_root: PageId(1), page_count: base_sb.page_count + 1,
            feature_flags: base_sb.feature_flags, pages: vec![(PageId(1), encode_page(4096, &p).unwrap())],
        }).unwrap();
        let err = wal.checkpoint_into(&c, 1).unwrap_err();
        assert!(err.message.contains("overwrites existing page id 1"), "err={}", err.message);
        assert_eq!(c.commit_seq(), seq1);

        // Shrinking page_count must also be rejected.
        wal.reset(seq1, 1).unwrap();
        let shrink_pc = base_sb.page_count - 1;
        wal.append_commit(&WalCommitFrame {
            commit_seq: CommitSeq(seq1.0 + 1), directory_root: PageId(shrink_pc), page_count: shrink_pc,
            feature_flags: base_sb.feature_flags, pages: vec![],
        }).unwrap();
        let err = wal.checkpoint_into(&c, 1).unwrap_err();
        assert!(err.message.contains("shrinks page_count"), "err={}", err.message);
        assert_eq!(c.commit_seq(), seq1);
    }

    #[test]
    fn oversized_frame_header_rejected_without_allocation() {
        let (vfs, sb, path) = (MemVfs::new(), sample_sb(), Path::new("/huge.wal"));
        let wal = MicroWal::create(&vfs, path, sample_hdr(&sb, 0), SyncMode::Off).unwrap();
        let entry_count = (MAX_WAL_FRAME_BYTES / (ENTRY_ID_LEN as u64 + 4096)) as u32 + 1;
        let payload_len = entry_count as u64 * (ENTRY_ID_LEN as u64 + 4096);
        let mut fhdr = [0u8; WAL_FRAME_HEADER_LEN];
        fhdr[0..4].copy_from_slice(&WAL_FRAME_MAGIC);
        fhdr[4..8].copy_from_slice(&entry_count.to_le_bytes());
        fhdr[8..16].copy_from_slice(&2u64.to_le_bytes());
        fhdr[16..24].copy_from_slice(&1u64.to_le_bytes());
        fhdr[24..32].copy_from_slice(&1u64.to_le_bytes());
        fhdr[40..48].copy_from_slice(&payload_len.to_le_bytes());
        wal.file.write_all_at(WAL_HEADER_LEN as u64, &fhdr).unwrap();
        drop(wal);
        let (_, report) = MicroWal::open(&vfs, path, &sb, 0, SyncMode::Off).unwrap();
        assert!(report.truncated_tail && report.frames.is_empty());
        assert!(report.stop_reason.unwrap().contains("MAX_WAL_FRAME_BYTES"));
    }
}
