//! CRC32C-framed micro-WAL sidecar (`PGAWAL01` legacy sequential and `PGAWAL02` 4 KiB-aligned
//! ring buffer, amendments `storage-micro-wal` and `storage-micro-wal-v2-ring`).
//!
//! `read_valid_frames` dispatches by 8-byte magic (`b"PGAWAL01"` vs `b"PGAWAL02"`). Writable opens
//! encountering `PGAWAL01` checkpoint its frames, unlink the v1 file, and (when `micro_wal = true`)
//! create a pre-allocated `PGAWAL02` ring once. Zero `unsafe` code, zero new dependencies,
//! `wasm32-unknown-unknown` clean.

pub mod group;
pub mod ring;
pub mod ring_codec;
pub mod v1;

pub use group::{GroupCommitOutcome, WalGroupCommit, WAL_GROUP_MAX_BYTES, WAL_GROUP_MAX_FRAMES};
pub use ring::{
    align_up_4k, encode_v2_commit_frame, encode_wrap_pad_frame, v2_frame_len_for,
    validate_wal_ring_bytes, WalRing, WalV2Header, WAL_ALIGN, WAL_V2_DEFAULT_RING_BYTES,
    WAL_V2_FRAME_COMMIT, WAL_V2_FRAME_CRC_LEN, WAL_V2_FRAME_HEADER_LEN, WAL_V2_FRAME_MAGIC,
    WAL_V2_FRAME_WRAP_PAD, WAL_V2_HEADER_LEN, WAL_V2_MAGIC, WAL_V2_MIN_RING_BYTES,
    WAL_V2_RING_OFFSET, WAL_V2_SLOT_A_OFFSET, WAL_V2_SLOT_B_OFFSET, WAL_V2_VERSION,
};
pub use v1::{
    frame_len_for, MicroWal, WAL_FRAME_CRC_LEN, WAL_FRAME_HEADER_LEN, WAL_FRAME_MAGIC,
    WAL_HEADER_LEN, WAL_MAGIC,
};

use crate::container::handle::{ContainerInner, ContainerState};
use crate::container::write::WriteTxn;
use crate::container::Container;
use crate::error;
use crate::format::consts::{
    FEATURE_ENCRYPTED_PAGES, FEATURE_REQUIRED_MASK, KNOWN_FEATURES,
};
use crate::format::page::decode_page;
use crate::format::superblock::Superblock;
use crate::io::{parent_dir, sibling_path, FileIo, Vfs, WalSyncMethod};
use pgarbor_common::{CommitSeq, DatabaseUuid, PageId, PgError, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;

pub const WAL_SUFFIX: &str = ".wal";
pub const MAX_WAL_FRAME_BYTES: u64 = 64 * 1024 * 1024;
/// Wake the background checkpointer once the micro-WAL reaches 32 MiB (matching
/// `DEFERRED_WAKE_BYTES` / half of the default 64 MiB ring).
pub const WAL_CHECKPOINT_BYTES: u64 = 32 * 1024 * 1024;
/// Maximum v1 WAL offset eligible for fast-path appends before falling back to CoW + reset.
pub const WAL_MAX_BYTES: u64 = 64 * 1024 * 1024;
/// Maximum retry attempts waiting for concurrent deferred writers to quiesce during WAL
/// attach, detach, or page-generation updates.
pub const MAX_WAL_QUIESCE_RETRIES: usize = 64;
pub(crate) const ENTRY_ID_LEN: usize = 8;

/// Default micro-WAL sidecar path for a container file (`<path>.wal`).
pub fn wal_path_for(path: &Path) -> PathBuf { sibling_path(path, WAL_SUFFIX) }
/// Temporary path used for atomic micro-WAL creation / v1 header resets (`<path>.wal.tmp`).
pub fn wal_tmp_path_for(path: &Path) -> PathBuf { sibling_path(&wal_path_for(path), ".tmp") }

/// Validated identity header common to `PGAWAL01` and `PGAWAL02`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WalHeader {
    pub db_uuid: DatabaseUuid,
    pub page_size: u32,
    pub base_commit_seq: CommitSeq,
    pub base_page_generation: u64,
}

impl WalHeader {
    /// Encode the 52-byte little-endian `PGAWAL01` header with trailing CRC32C over bytes `0..48`.
    pub fn encode(&self) -> Result<[u8; WAL_HEADER_LEN]> { v1::encode_v1_header(self) }
    /// Decode and CRC32C-verify a 52-byte `PGAWAL01` header.
    pub fn decode(bytes: &[u8]) -> Result<WalHeader> { v1::decode_v1_header(bytes) }

    /// Validate database identity, page size, page generation, and base commit ordering.
    pub fn validate_against(&self, sb: &Superblock, expected_page_generation: u64) -> Result<()> {
        if self.db_uuid != sb.db_uuid {
            return Err(error::corrupt("micro-WAL db_uuid does not match container superblock"));
        }
        if self.page_size != sb.page_size {
            return Err(error::corrupt(format!(
                "micro-WAL page_size {} does not match container page_size {}",
                self.page_size, sb.page_size
            )));
        }
        if self.base_page_generation != expected_page_generation {
            return Err(error::corrupt(format!(
                "micro-WAL page_generation {} does not match container generation {expected_page_generation}",
                self.base_page_generation
            )));
        }
        if self.base_commit_seq > sb.commit_seq {
            return Err(error::corrupt(format!(
                "micro-WAL base_commit_seq {} is ahead of container commit_seq {}",
                self.base_commit_seq.0, sb.commit_seq.0
            )));
        }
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
    /// Byte offset immediately after the last valid frame (or header start if none).
    pub valid_bytes: u64,
    /// Physical byte length observed when scanning.
    pub file_bytes: u64,
    /// True if a torn, corrupt, epoch-mismatched, or non-monotonic tail frame was ignored.
    pub truncated_tail: bool,
    /// Human-readable reason when recovery stopped before EOF / full ring.
    pub stop_reason: Option<String>,
    /// Ring-buffer metadata when the sidecar is `PGAWAL02`; `None` for `PGAWAL01`.
    pub ring_meta: Option<WalRingMeta>,
}

/// Peek the 8-byte magic of an open micro-WAL file.
pub(crate) fn peek_wal_magic(file: &dyn FileIo, path: &Path) -> Result<[u8; 8]> {
    let file_bytes = file.len().map_err(|e| error::read_failed(path, &e))?;
    if file_bytes < 8 {
        return Err(error::corrupt(format!(
            "micro-WAL \"{}\" is truncated: {file_bytes} bytes (magic needs 8)",
            path.display()
        )));
    }
    let mut magic = [0u8; 8];
    file.read_exact_at(0, &mut magic)
        .map_err(|e| error::read_failed(path, &e))?;
    Ok(magic)
}

/// Peek `PGAWAL02` ring metadata from an open micro-WAL sidecar without validating frames.
/// Returns `Ok(None)` for `PGAWAL01` sidecars.
pub fn peek_wal_ring_meta(file: &dyn FileIo, path: &Path) -> Result<Option<WalRingMeta>> {
    let magic = peek_wal_magic(file, path)?;
    if magic == WAL_MAGIC {
        return Ok(None);
    }
    if magic != WAL_V2_MAGIC {
        return Err(error::corrupt(format!(
            "micro-WAL \"{}\" has unrecognized magic",
            path.display()
        )));
    }
    let file_bytes = file.len().map_err(|e| error::read_failed(path, &e))?;
    if file_bytes < ring_codec::WAL_V2_RING_OFFSET {
        return Err(error::corrupt(format!(
            "PGAWAL02 micro-WAL \"{}\" is truncated: {file_bytes} bytes (headers need {})",
            path.display(),
            ring_codec::WAL_V2_RING_OFFSET
        )));
    }
    let mut slot_a = [0u8; ring_codec::WAL_ALIGN as usize];
    let mut slot_b = [0u8; ring_codec::WAL_ALIGN as usize];
    file.read_exact_at(0, &mut slot_a)
        .map_err(|e| error::read_failed(path, &e))?;
    file.read_exact_at(ring_codec::WAL_ALIGN, &mut slot_b)
        .map_err(|e| error::read_failed(path, &e))?;
    let (_slot, hdr) = ring_codec::choose_v2_slot(&slot_a, &slot_b)?;
    Ok(Some(hdr.ring_meta()))
}

/// Validate header identity/generation and recover valid frames, dispatching on magic
/// (`b"PGAWAL01"` vs `b"PGAWAL02"`).
pub fn read_valid_frames(
    file: &dyn FileIo,
    path: &Path,
    expected_sb: &Superblock,
    expected_page_generation: u64,
) -> Result<WalRecoveryReport> {
    match peek_wal_magic(file, path)? {
        WAL_MAGIC => v1::read_valid_v1_frames(file, path, expected_sb, expected_page_generation),
        WAL_V2_MAGIC => {
            ring::read_v2_recovery(file, path, expected_sb, expected_page_generation).map(|(r, _)| r)
        }
        _ => Err(error::corrupt("micro-WAL header has bad magic")),
    }
}

/// Active micro-WAL backend stored inside `ContainerInner`.
pub(crate) enum WalBackend {
    V1(MicroWal),
    V2(WalRing),
}

impl WalBackend {
    fn path(&self) -> &Path {
        match self {
            WalBackend::V1(w) => w.path(),
            WalBackend::V2(r) => r.path(),
        }
    }
    fn last_commit_seq(&self) -> CommitSeq {
        match self {
            WalBackend::V1(w) => w.last_commit_seq(),
            WalBackend::V2(r) => r.last_commit_seq(),
        }
    }
    fn frames_written(&self) -> u64 {
        match self {
            WalBackend::V1(w) => w.frames_written(),
            WalBackend::V2(r) => r.frames_written(),
        }
    }
    fn reset(&mut self, base_commit_seq: CommitSeq, base_page_generation: u64) -> Result<()> {
        match self {
            WalBackend::V1(w) => w.reset(base_commit_seq, base_page_generation),
            WalBackend::V2(r) => r.reset(base_commit_seq, base_page_generation),
        }
    }
}

/// Error returned when micro-WAL is requested or present on an encrypted container.
pub fn wal_enc_error() -> PgError {
    PgError::unimplemented("STORAGE-WAL-ENC", "micro-WAL does not support encrypted containers")
}

/// Read the highest recorded `page_generation` across `Mfile_identity`, `Mbackup_identity`,
/// and `Mpage_generation`.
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

fn wal_quiesce_error(op: &str) -> PgError {
    PgError::new(
        pgarbor_common::SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
        format!(
            "cannot {op}: concurrent deferred writers did not quiesce after {MAX_WAL_QUIESCE_RETRIES} retries"
        ),
    )
}

impl Container {
    /// Attach an open/created `PGAWAL01` [`MicroWal`] with its matching `page_generation`.
    pub fn attach_wal(&self, wal: MicroWal, page_generation: u64) {
        let _dur = self.inner.slot_sync.lock().unwrap_or_else(|e| e.into_inner());
        let _grp = self.inner.wal_group.lock_mu();
        self.inner.wal_group.set_durable(wal.last_commit_seq());
        self.inner.wal_page_generation.store(page_generation, Ordering::Release);
        *self.inner.wal.lock().unwrap_or_else(|e| e.into_inner()) = Some(WalBackend::V1(wal));
    }

    /// Attach an open/created `PGAWAL02` [`WalRing`] with its matching `page_generation`.
    pub fn attach_wal_ring(&self, ring: WalRing, page_generation: u64) {
        let _dur = self.inner.slot_sync.lock().unwrap_or_else(|e| e.into_inner());
        let _grp = self.inner.wal_group.lock_mu();
        self.inner.wal_group.set_durable(ring.last_commit_seq());
        self.inner.wal_page_generation.store(page_generation, Ordering::Release);
        *self.inner.wal.lock().unwrap_or_else(|e| e.into_inner()) = Some(WalBackend::V2(ring));
    }

    pub fn has_wal(&self) -> bool {
        self.inner.wal.lock().unwrap_or_else(|e| e.into_inner()).is_some()
    }
    pub fn wal_page_generation(&self) -> u64 {
        self.inner.wal_page_generation.load(Ordering::Acquire)
    }
    pub fn wal_ring_meta(&self) -> Option<WalRingMeta> {
        let guard = self.inner.wal.lock().unwrap_or_else(|e| e.into_inner());
        match guard.as_ref() {
            Some(WalBackend::V2(r)) => Some(r.ring_meta()),
            _ => None,
        }
    }
    pub fn wal_durable_seq(&self) -> u64 {
        self.inner.wal_group.durable_seq()
    }

    /// Flush pending durable frames, update the stored `page_generation`, and reset any attached
    /// micro-WAL under `writer -> slot_sync -> wal_group_mu -> wal`.
    pub fn update_wal_page_generation(&self, page_generation: u64) -> Result<()> {
        if self.inner.read_only {
            return Ok(());
        }
        for _ in 0..MAX_WAL_QUIESCE_RETRIES {
            self.flush_durable()?;
            let _writer = self.inner.writer.lock().unwrap_or_else(|e| e.into_inner());
            let _dur = self.inner.slot_sync.lock().unwrap_or_else(|e| e.into_inner());
            self.inner.check_writable()?;
            if self.inner.has_pending.load(Ordering::Acquire) {
                continue;
            }
            let sb = self.inner.current().sb;
            let _grp = self.inner.wal_group.lock_mu();
            self.inner.wal_page_generation.store(page_generation, Ordering::Release);
            let mut wal_guard = self.inner.wal.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(wal) = wal_guard.as_mut()
                && let Err(e) = wal.reset(sb.commit_seq, page_generation)
            {
                self.inner
                    .poison(format!("WAL page_generation reset failed: {}", e.message));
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
        if self.inner.read_only {
            return Ok(());
        }
        for _ in 0..MAX_WAL_QUIESCE_RETRIES {
            self.flush_durable()?;
            let _writer = self.inner.writer.lock().unwrap_or_else(|e| e.into_inner());
            let _dur = self.inner.slot_sync.lock().unwrap_or_else(|e| e.into_inner());
            self.inner.check_writable()?;
            if self.inner.has_pending.load(Ordering::Acquire) {
                continue;
            }
            return unlink_wal_under_slot_sync(&self.inner);
        }
        Err(wal_quiesce_error("detach micro-WAL"))
    }

    /// Create and attach a pre-allocated `PGAWAL02` ring at `<path>.wal`.
    pub fn create_and_attach_wal(&self, page_generation: u64) -> Result<()> {
        if self.inner.read_only {
            return Ok(());
        }
        for _ in 0..MAX_WAL_QUIESCE_RETRIES {
            self.flush_durable()?;
            let _writer = self.inner.writer.lock().unwrap_or_else(|e| e.into_inner());
            let _dur = self.inner.slot_sync.lock().unwrap_or_else(|e| e.into_inner());
            self.inner.check_writable()?;
            if self.inner.has_pending.load(Ordering::Acquire) {
                continue;
            }
            let sb = self.inner.current().sb;
            let hdr = WalHeader {
                db_uuid: sb.db_uuid,
                page_size: sb.page_size,
                base_commit_seq: sb.commit_seq,
                base_page_generation: page_generation,
            };
            let ring = WalRing::create(
                self.inner.vfs.clone(),
                &wal_path_for(&self.inner.path),
                hdr,
                self.inner.wal_ring_bytes,
                self.inner.sync,
                WalSyncMethod::from_u8(self.inner.wal_sync_method.load(Ordering::Acquire)),
            )?;
            let _grp = self.inner.wal_group.lock_mu();
            self.inner.wal_group.set_durable(sb.commit_seq);
            self.inner.wal_page_generation.store(page_generation, Ordering::Release);
            *self.inner.wal.lock().unwrap_or_else(|e| e.into_inner()) = Some(WalBackend::V2(ring));
            return Ok(());
        }
        Err(wal_quiesce_error("create and attach micro-WAL"))
    }
}

/// Attempt the 1-flush micro-WAL fast path for `tx`. Caller holds `tx.guard` (`writer`).
/// Lock order: `writer -> slot_sync -> wal_group_mu -> wal -> deferred -> {meta, state}`.
pub(crate) fn try_commit_wal(
    tx: &mut WriteTxn<'_>,
    page_count: u64,
    new_features: u64,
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
    let dirty_bytes = (tx.dirty.len() as u64).saturating_mul(u64::from(ps));
    if tx.pager.deferred_bytes().saturating_add(dirty_bytes)
        > crate::pager::pager::DEFERRED_FLUSH_BYTES as u64
    {
        return Ok(None);
    }
    let _dur = tx.inner.slot_sync.lock().unwrap_or_else(|e| e.into_inner());
    tx.inner.check_writable()?;
    let _grp = tx.inner.wal_group.lock_mu();
    let mut wal_guard = tx.inner.wal.lock().unwrap_or_else(|e| e.into_inner());
    let Some(backend) = wal_guard.as_mut() else {
        return Ok(None);
    };
    let wake = match backend {
        WalBackend::V1(wal) => {
            let Some(frame_bytes) = frame_len_for(ps, tx.dirty.len()) else {
                return Ok(None);
            };
            if frame_bytes > MAX_WAL_FRAME_BYTES
                || wal.is_poisoned()
                || wal.write_offset() >= WAL_MAX_BYTES
                || tx.commit_seq <= wal.last_commit_seq()
            {
                return Ok(None);
            }
            let off = match wal.append_dirty_pages(
                tx.commit_seq,
                tx.directory_root,
                page_count,
                new_features,
                &tx.dirty,
            ) {
                Ok(off) => off,
                Err(e) => {
                    if wal.is_poisoned() {
                        tx.inner.poison(format!("WAL sync failed: {}", e.message));
                    }
                    return Err(e);
                }
            };
            pgarbor_common::iocounts::note(|c| {
                c.wal_records += 1;
                c.wal_bytes += frame_bytes;
            });
            tx.inner.wal_group.publish_durable(tx.commit_seq);
            off >= WAL_CHECKPOINT_BYTES
        }
        WalBackend::V2(ring) => {
            if ring.is_poisoned() || tx.commit_seq <= ring.last_commit_seq() {
                return Ok(None);
            }
            match ring.append_dirty_pages(
                tx.commit_seq,
                tx.directory_root,
                page_count,
                new_features,
                &tx.dirty,
            ) {
                Ok(ring::RingAppendResult::Appended { last_seq, wake_checkpoint }) => {
                    tx.inner.wal_group.publish_durable(last_seq);
                    wake_checkpoint
                }
                Ok(ring::RingAppendResult::NeedsCheckpoint) => return Ok(None),
                Err(e) => {
                    if ring.is_poisoned() {
                        tx.inner.poison(format!("WAL sync failed: {}", e.message));
                    }
                    return Err(e);
                }
            }
        }
    };
    drop(wal_guard);
    drop(_grp);
    let new_sb = Superblock {
        commit_seq: tx.commit_seq,
        directory_root: tx.directory_root,
        page_count,
        feature_flags: new_features,
        ..tx.base
    };
    let grown = page_count.saturating_sub(tx.base.page_count);
    pgarbor_common::iocounts::note(|c| {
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
    tx.inner.publish(ContainerState {
        pager: tx.pager.clone(),
        sb: new_sb,
        slot: target_slot,
    });
    tx.guard.commits += 1;
    Ok(Some((new_sb.commit_seq, wake)))
}

/// Reset the attached micro-WAL after a CoW fallback commit or durable flush.
/// Caller holds `slot_sync` (and `writer` for CoW fallback).
pub(crate) fn reset_wal_locked(
    inner: &ContainerInner,
    seq: CommitSeq,
    only_if_flushed: bool,
) -> Result<()> {
    let _grp = inner.wal_group.lock_mu();
    let mut wal_guard = inner.wal.lock().unwrap_or_else(|e| e.into_inner());
    let Some(wal) = wal_guard.as_mut() else {
        return Ok(());
    };
    if only_if_flushed && (wal.frames_written() == 0 || wal.last_commit_seq() > seq) {
        return Ok(());
    }
    let pg = inner.wal_page_generation.load(Ordering::Acquire);
    wal.reset(seq, pg)?;
    inner.wal_group.publish_durable(seq);
    Ok(())
}

pub(crate) fn unlink_wal_under_slot_sync(inner: &ContainerInner) -> Result<()> {
    let wal_path = {
        let _grp = inner.wal_group.lock_mu();
        inner
            .wal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .map(|w| w.path().to_path_buf())
    };
    let Some(wal_path) = wal_path else {
        return Ok(());
    };
    match inner.vfs.remove_file(&wal_path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => {
            return Err(PgError::io(
                &format!("could not remove file \"{}\"", wal_path.display()),
                &e,
            ));
        }
    }
    if inner.syncing() {
        let dir = parent_dir(&wal_path);
        inner.vfs.sync_dir(&dir).map_err(|e| error::fsync_failed(&dir, &e))?;
    }
    Ok(())
}

/// Fold verified frames into `container` as one durable CoW superblock transition.
/// Caller holds `writer` and `slot_sync`.
pub(crate) fn fold_and_apply_checkpoint(
    container: &Container,
    st: &ContainerState,
    frames: &[WalCommitFrame],
) -> Result<CommitSeq> {
    let sb = st.sb;
    let last = frames
        .last()
        .ok_or_else(|| PgError::internal("fold_and_apply_checkpoint called with empty frames"))?;
    let mut folded: BTreeMap<PageId, Vec<u8>> = BTreeMap::new();
    let mut merged_features = sb.feature_flags;
    let mut prev_page_count = sb.page_count;
    for frame in frames {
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
            "WAL checkpoint shrinks page_count from {} to {}",
            sb.page_count, last.page_count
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
    for (&id, bytes) in &folded {
        decode_page(sb.page_size, id, bytes)?;
    }

    let new_sb = Superblock {
        feature_flags: merged_features,
        commit_seq: last.commit_seq,
        directory_root: last.directory_root,
        page_count: last.page_count,
        ..sb
    };
    let slot_image = new_sb.encode()?;
    st.pager.flush_deferred_detached()?;
    let mut pages: Vec<(PageId, Vec<u8>)> = folded.into_iter().collect();
    if !pages.is_empty() {
        st.pager.write_pages(&mut pages)?;
    }
    st.pager.cache().clear()?;
    if container.inner.syncing()
        && let Err(e) = st.pager.sync_barrier()
    {
        container
            .inner
            .poison(format!("fsync before WAL checkpoint superblock failed: {}", e.message));
        return Err(e);
    }
    let next_slot = {
        let mut meta = container.inner.meta.lock().unwrap_or_else(|e| e.into_inner());
        meta.sync_after_compaction(&st.pager, &sb, st.slot);
        1 - meta.durable_slot
    };
    if let Err(e) = st.pager.write_slot(next_slot, &slot_image) {
        container
            .inner
            .poison(format!("WAL checkpoint superblock write failed: {}", e.message));
        return Err(e);
    }
    if container.inner.syncing() {
        if let Err(e) = st.pager.sync_data() {
            container
                .inner
                .poison(format!("fsync after WAL checkpoint superblock failed: {}", e.message));
            return Err(e);
        }
        pgarbor_common::iocounts::note(|c| c.wal_syncs += 1);
    }
    container.inner.publish(ContainerState {
        pager: Arc::clone(&st.pager),
        sb: new_sb,
        slot: next_slot,
    });
    let mut meta = container.inner.meta.lock().unwrap_or_else(|e| e.into_inner());
    (meta.durable_sb, meta.durable_slot) = (new_sb, next_slot);
    (meta.durable_pager, meta.pending_durable) = (Arc::downgrade(&st.pager), None);
    container.inner.unlogged_deferred.store(false, Ordering::Release);
    container.inner.has_pending.store(false, Ordering::Release);
    Ok(new_sb.commit_seq)
}

pub(crate) fn reject_encrypted(vfs: &dyn Vfs, feature_flags: u64) -> Result<()> {
    if vfs.is_encrypted() || (feature_flags & FEATURE_ENCRYPTED_PAGES) != 0 {
        return Err(wal_enc_error());
    }
    Ok(())
}

pub(crate) fn validate_frame_meta(
    commit_seq: CommitSeq,
    directory_root: PageId,
    page_count: u64,
    feature_flags: u64,
) -> Result<()> {
    if commit_seq.0 == 0 || commit_seq.0 == u64::MAX {
        return Err(PgError::internal(format!("invalid WAL commit_seq {}", commit_seq.0)));
    }
    if directory_root.0 > page_count {
        return Err(PgError::internal(format!(
            "WAL directory_root {} beyond page_count {page_count}",
            directory_root.0
        )));
    }
    if (feature_flags & FEATURE_ENCRYPTED_PAGES) != 0 {
        return Err(wal_enc_error());
    }
    let unknown = feature_flags & FEATURE_REQUIRED_MASK & !KNOWN_FEATURES;
    if unknown != 0 {
        return Err(PgError::internal(format!(
            "unsupported WAL feature flags 0x{unknown:016x}"
        )));
    }
    Ok(())
}

pub(crate) fn decode_entries(
    payload: &[u8],
    entry_count: u32,
    ps: usize,
    page_count: u64,
) -> std::result::Result<Vec<(PageId, Vec<u8>)>, String> {
    let entry_len = ENTRY_ID_LEN + ps;
    let mut out = Vec::with_capacity(entry_count as usize);
    let mut seen = BTreeSet::new();
    let mut pos = 0usize;
    for _ in 0..entry_count {
        let id = PageId(read_u64(payload, pos).map_err(|e| e.message.clone())?);
        if id.is_none() || id.0 > page_count {
            return Err(format!("page id {} out of range 1..={page_count}", id.0));
        }
        if !seen.insert(id) {
            return Err(format!("duplicate page id {} in frame", id.0));
        }
        let img = payload
            .get(pos + ENTRY_ID_LEN..pos + entry_len)
            .ok_or_else(|| "truncated page entry".to_string())?;
        out.push((id, img.to_vec()));
        pos += entry_len;
    }
    Ok(out)
}

pub(crate) fn sync_wal_file(file: &dyn FileIo, path: &Path) -> Result<()> {
    file.sync_data().map_err(|e| error::fsync_failed(path, &e))?;
    pgarbor_common::iocounts::note(|c| c.wal_syncs += 1);
    Ok(())
}

pub(crate) fn sync_wal_file_with(
    file: &dyn FileIo,
    path: &Path,
    method: WalSyncMethod,
) -> Result<()> {
    file.sync_with(method).map_err(|e| error::fsync_failed(path, &e))?;
    pgarbor_common::iocounts::note(|c| c.wal_syncs += 1);
    Ok(())
}

pub(crate) fn read_u32(bytes: &[u8], off: usize) -> Result<u32> {
    let s = bytes
        .get(off..off + 4)
        .ok_or_else(|| PgError::internal("WAL u32 field out of bounds"))?;
    let mut b = [0u8; 4];
    b.copy_from_slice(s);
    Ok(u32::from_le_bytes(b))
}

pub(crate) fn read_u64(bytes: &[u8], off: usize) -> Result<u64> {
    let s = bytes
        .get(off..off + 8)
        .ok_or_else(|| PgError::internal("WAL u64 field out of bounds"))?;
    let mut b = [0u8; 8];
    b.copy_from_slice(s);
    Ok(u64::from_le_bytes(b))
}

#[cfg(test)]
#[path = "../wal_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "ring_tests.rs"]
mod ring_tests;
