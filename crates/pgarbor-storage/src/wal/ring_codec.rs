//! Pre-allocated 4 KiB-aligned ring-buffer micro-WAL (`PGAWAL02`, amendment `storage-micro-wal-v2-ring`).
//!
//! Layout:
//! - `0x0000..0x0FFF`: Header Slot A (`WAL_V2_HEADER_LEN = 96`, zero-padded to 4 KiB).
//! - `0x1000..0x1FFF`: Header Slot B (`WAL_V2_HEADER_LEN = 96`, zero-padded to 4 KiB).
//! - `0x2000..8192 + ring_capacity`: Pre-allocated ring region (`ring_capacity % 4096 == 0`).
//!
//! Checkpoint header advancement writes ONLY the inactive 4 KiB header slot with a strictly
//! bumped `wal_epoch`, updated `base_commit_seq`, and `head_offset`, followed by one
//! `sync_with(method)`. No `.tmp` file creation, `rename`, `reopen`, or `sync_dir` occurs.

use super::{
    decode_entries, read_u32, read_u64,
    validate_frame_meta, WalCommitFrame, WalHeader, WalRecoveryReport,
    WalRingMeta, ENTRY_ID_LEN, MAX_WAL_FRAME_BYTES, WAL_MAGIC,
};
use crate::error;
use crate::format::consts::is_valid_page_size;
use crate::format::superblock::Superblock;
use crate::io::FileIo;
use pgarbor_common::{CommitSeq, DatabaseUuid, PageId, PgError, Result, SqlState};
use std::collections::BTreeSet;
use std::path::Path;

pub const WAL_ALIGN: u64 = 4096;
pub const WAL_V2_MAGIC: [u8; 8] = *b"PGAWAL02";
pub const WAL_V2_VERSION: u32 = 2;
pub const WAL_V2_HEADER_LEN: usize = 96;
pub const WAL_V2_SLOT_A_OFFSET: u64 = 0x0000;
pub const WAL_V2_SLOT_B_OFFSET: u64 = 0x1000;
pub const WAL_V2_RING_OFFSET: u64 = 0x2000;
pub const WAL_V2_MIN_RING_BYTES: u64 = 16 * 1024 * 1024;
pub const WAL_V2_DEFAULT_RING_BYTES: u64 = 64 * 1024 * 1024;
pub const WAL_V2_FRAME_MAGIC: [u8; 4] = *b"PGW2";
pub const WAL_V2_FRAME_HEADER_LEN: usize = 72;
pub const WAL_V2_FRAME_CRC_LEN: usize = 4;
pub const WAL_V2_FRAME_COMMIT: u32 = 1;
pub const WAL_V2_FRAME_WRAP_PAD: u32 = 2;

/// Round `n` up to the next multiple of `WAL_ALIGN` (4096 bytes).
pub const fn align_up_4k(n: u64) -> Option<u64> {
    match n.checked_add(WAL_ALIGN - 1) {
        Some(v) => Some(v & !(WAL_ALIGN - 1)),
        None => None,
    }
}

/// Public validator for `wal_ring_bytes`: multiple of 4096 and at least 16 MiB.
pub fn validate_wal_ring_bytes(ring_bytes: u64) -> Result<()> {
    if ring_bytes < WAL_V2_MIN_RING_BYTES || !ring_bytes.is_multiple_of(WAL_ALIGN) {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!(
                "invalid wal_ring_bytes {ring_bytes}: must be a multiple of {WAL_ALIGN} and at least {WAL_V2_MIN_RING_BYTES} bytes"
            ),
        ));
    }
    WAL_V2_RING_OFFSET.checked_add(ring_bytes).ok_or_else(|| {
        PgError::new(SqlState::INVALID_PARAMETER_VALUE, "wal_ring_bytes overflows u64")
    })?;
    Ok(())
}

/// Internal ring size validator allowing smaller 4 KiB-aligned rings in unit tests.
pub(crate) fn validate_ring_capacity_internal(ring_bytes: u64) -> Result<()> {
    if ring_bytes < WAL_ALIGN * 2 || !ring_bytes.is_multiple_of(WAL_ALIGN) {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!(
                "invalid PGAWAL02 ring_capacity {ring_bytes}: must be a multiple of {WAL_ALIGN} and at least {} bytes",
                WAL_ALIGN * 2
            ),
        ));
    }
    WAL_V2_RING_OFFSET.checked_add(ring_bytes).ok_or_else(|| {
        PgError::new(SqlState::INVALID_PARAMETER_VALUE, "ring_capacity overflows u64")
    })?;
    Ok(())
}

/// Encoded byte length (4 KiB-aligned) of a `PGW2` Commit frame carrying `dirty_pages` entries.
pub fn v2_frame_len_for(page_size: u32, dirty_pages: usize) -> Option<u64> {
    let entry_size = (ENTRY_ID_LEN as u64).checked_add(u64::from(page_size))?;
    let payload_len = (dirty_pages as u64).checked_mul(entry_size)?;
    let raw = (WAL_V2_FRAME_HEADER_LEN as u64)
        .checked_add(payload_len)?
        .checked_add(WAL_V2_FRAME_CRC_LEN as u64)?;
    align_up_4k(raw)
}

#[inline]
pub(crate) fn slot_offset(slot: usize) -> u64 {
    if slot == 0 { WAL_V2_SLOT_A_OFFSET } else { WAL_V2_SLOT_B_OFFSET }
}

/// Validated 96-byte `PGAWAL02` ping-pong header slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WalV2Header {
    pub db_uuid: DatabaseUuid,
    pub page_size: u32,
    pub ring_capacity: u64,
    pub wal_epoch: u64,
    pub base_commit_seq: CommitSeq,
    pub base_page_generation: u64,
    pub head_offset: u64,
    pub tail_offset: u64,
}

impl WalV2Header {
    pub fn encode_slot(&self) -> Result<[u8; WAL_ALIGN as usize]> {
        if !is_valid_page_size(self.page_size) {
            return Err(PgError::internal(format!("invalid WAL page size {}", self.page_size)));
        }
        if self.base_commit_seq.0 == 0 {
            return Err(PgError::internal("invalid WAL base_commit_seq 0"));
        }
        if self.wal_epoch == 0 {
            return Err(PgError::internal("invalid WAL wal_epoch 0"));
        }
        validate_ring_capacity_internal(self.ring_capacity)?;
        if !self.head_offset.is_multiple_of(WAL_ALIGN) || self.head_offset >= self.ring_capacity {
            return Err(PgError::internal(format!(
                "invalid WAL head_offset {} for ring_capacity {}",
                self.head_offset, self.ring_capacity
            )));
        }
        if !self.tail_offset.is_multiple_of(WAL_ALIGN) || self.tail_offset >= self.ring_capacity {
            return Err(PgError::internal(format!(
                "invalid WAL tail_offset {} for ring_capacity {}",
                self.tail_offset, self.ring_capacity
            )));
        }
        let mut slot = [0u8; WAL_ALIGN as usize];
        slot[0..8].copy_from_slice(&WAL_V2_MAGIC);
        slot[8..12].copy_from_slice(&WAL_V2_VERSION.to_le_bytes());
        // flags = 0 at 12..16
        slot[16..32].copy_from_slice(&self.db_uuid.0);
        slot[32..36].copy_from_slice(&self.page_size.to_le_bytes());
        // reserved = 0 at 36..40
        slot[40..48].copy_from_slice(&self.ring_capacity.to_le_bytes());
        slot[48..56].copy_from_slice(&self.wal_epoch.to_le_bytes());
        slot[56..64].copy_from_slice(&self.base_commit_seq.0.to_le_bytes());
        slot[64..72].copy_from_slice(&self.base_page_generation.to_le_bytes());
        slot[72..80].copy_from_slice(&self.head_offset.to_le_bytes());
        slot[80..88].copy_from_slice(&self.tail_offset.to_le_bytes());
        let crc = crc32c::crc32c(&slot[0..88]);
        slot[88..92].copy_from_slice(&crc.to_le_bytes());
        // reserved2 = 0 at 92..96
        Ok(slot)
    }

    pub fn decode(bytes: &[u8]) -> Result<WalV2Header> {
        let b = bytes.get(..WAL_V2_HEADER_LEN).ok_or_else(|| {
            error::corrupt(format!(
                "PGAWAL02 header truncated: {} of {WAL_V2_HEADER_LEN} bytes",
                bytes.len()
            ))
        })?;
        if b[0..8] != WAL_V2_MAGIC {
            return Err(error::corrupt("PGAWAL02 header has bad magic"));
        }
        let version = read_u32(b, 8)?;
        if version != WAL_V2_VERSION {
            return Err(error::corrupt(format!("unsupported PGAWAL02 header version {version}")));
        }
        let flags = read_u32(b, 12)?;
        if flags != 0 {
            return Err(error::corrupt(format!("unknown PGAWAL02 header flags 0x{flags:08x}")));
        }
        let stored_crc = read_u32(b, 88)?;
        let computed_crc = crc32c::crc32c(&b[0..88]);
        if stored_crc != computed_crc {
            return Err(error::corrupt(format!(
                "PGAWAL02 header CRC32C mismatch: stored 0x{stored_crc:08x}, computed 0x{computed_crc:08x}"
            )));
        }
        let page_size = read_u32(b, 32)?;
        if !is_valid_page_size(page_size) {
            return Err(error::corrupt(format!("PGAWAL02 header has invalid page_size {page_size}")));
        }
        if read_u32(b, 36)? != 0 || read_u32(b, 92)? != 0 {
            return Err(error::corrupt("PGAWAL02 header reserved field is nonzero"));
        }
        let ring_capacity = read_u64(b, 40)?;
        if ring_capacity < WAL_ALIGN * 2 || ring_capacity % WAL_ALIGN != 0 {
            return Err(error::corrupt(format!(
                "PGAWAL02 header has invalid ring_capacity {ring_capacity}"
            )));
        }
        let wal_epoch = read_u64(b, 48)?;
        if wal_epoch == 0 {
            return Err(error::corrupt("PGAWAL02 header has invalid wal_epoch 0"));
        }
        let base_commit_seq = read_u64(b, 56)?;
        if base_commit_seq == 0 {
            return Err(error::corrupt("PGAWAL02 header has invalid base_commit_seq 0"));
        }
        let head_offset = read_u64(b, 72)?;
        let tail_offset = read_u64(b, 80)?;
        if !head_offset.is_multiple_of(WAL_ALIGN) || head_offset >= ring_capacity {
            return Err(error::corrupt(format!(
                "PGAWAL02 header has invalid head_offset {head_offset}"
            )));
        }
        if !tail_offset.is_multiple_of(WAL_ALIGN) || tail_offset >= ring_capacity {
            return Err(error::corrupt(format!(
                "PGAWAL02 header has invalid tail_offset {tail_offset}"
            )));
        }
        let mut uuid = [0u8; 16];
        uuid.copy_from_slice(&b[16..32]);
        Ok(WalV2Header {
            db_uuid: DatabaseUuid(uuid),
            page_size,
            ring_capacity,
            wal_epoch,
            base_commit_seq: CommitSeq(base_commit_seq),
            base_page_generation: read_u64(b, 64)?,
            head_offset,
            tail_offset,
        })
    }

    pub fn as_v1_header(&self) -> WalHeader {
        WalHeader {
            db_uuid: self.db_uuid,
            page_size: self.page_size,
            base_commit_seq: self.base_commit_seq,
            base_page_generation: self.base_page_generation,
        }
    }

    pub fn ring_meta(&self) -> WalRingMeta {
        WalRingMeta {
            format: "PGAWAL02",
            wal_epoch: self.wal_epoch,
            ring_capacity: self.ring_capacity,
            head_offset: self.head_offset,
        }
    }
}

/// Elect the active ping-pong header slot (`0` = Slot A, `1` = Slot B).
pub(crate) fn choose_v2_slot(
    slot_a: &[u8; WAL_ALIGN as usize],
    slot_b: &[u8; WAL_ALIGN as usize],
) -> Result<(usize, WalV2Header)> {
    let a = WalV2Header::decode(slot_a);
    let b = WalV2Header::decode(slot_b);
    match (a, b) {
        (Ok(ha), Ok(hb)) => {
            if ha.wal_epoch == hb.wal_epoch {
                if slot_a[..WAL_V2_HEADER_LEN] != slot_b[..WAL_V2_HEADER_LEN] {
                    return Err(error::corrupt(format!(
                        "PGAWAL02 header slots have equal wal_epoch {} with differing bytes",
                        ha.wal_epoch
                    )));
                }
                Ok((0, ha))
            } else if ha.wal_epoch > hb.wal_epoch {
                Ok((0, ha))
            } else {
                Ok((1, hb))
            }
        }
        (Ok(ha), Err(_)) => Ok((0, ha)),
        (Err(_), Ok(hb)) => Ok((1, hb)),
        (Err(ea), Err(eb)) => Err(error::corrupt(format!(
            "both PGAWAL02 header slots are invalid: slot A ({}); slot B ({})",
            ea.message, eb.message
        ))),
    }
}

/// Encode a 4 KiB `PGW2` `WrapPad` frame stamped with `wal_epoch` and `commit_seq`.
pub fn encode_wrap_pad_frame(wal_epoch: u64, commit_seq: CommitSeq) -> [u8; WAL_ALIGN as usize] {
    let mut buf = [0u8; WAL_ALIGN as usize];
    buf[0..4].copy_from_slice(&WAL_V2_FRAME_MAGIC);
    buf[4..8].copy_from_slice(&WAL_V2_FRAME_WRAP_PAD.to_le_bytes());
    buf[8..16].copy_from_slice(&wal_epoch.to_le_bytes());
    buf[16..24].copy_from_slice(&commit_seq.0.to_le_bytes());
    // directory_root = 0, page_count = 0, feature_flags = 0, entry_count = 0, reserved = 0, payload_len = 0
    buf[64..72].copy_from_slice(&WAL_ALIGN.to_le_bytes());
    let crc = crc32c::crc32c(&buf[0..WAL_V2_FRAME_HEADER_LEN]);
    buf[WAL_V2_FRAME_HEADER_LEN..WAL_V2_FRAME_HEADER_LEN + WAL_V2_FRAME_CRC_LEN]
        .copy_from_slice(&crc.to_le_bytes());
    buf
}

/// Encode a `WalCommitFrame` into a 4 KiB-aligned `PGW2` frame stamped with `wal_epoch`.
pub fn encode_v2_commit_frame(
    frame: &WalCommitFrame,
    page_size: u32,
    wal_epoch: u64,
) -> Result<Vec<u8>> {
    if !is_valid_page_size(page_size) {
        return Err(PgError::internal(format!("invalid WAL page size {page_size}")));
    }
    validate_frame_meta(frame.commit_seq, frame.directory_root, frame.page_count, frame.feature_flags)?;
    let entry_count = u32::try_from(frame.pages.len())
        .map_err(|_| PgError::internal("WAL frame has more than u32::MAX pages"))?;
    let ps = page_size as usize;
    let entry_size = ENTRY_ID_LEN
        .checked_add(ps)
        .ok_or_else(|| PgError::internal("WAL entry overflow"))?;
    let payload_len = (entry_count as u64)
        .checked_mul(entry_size as u64)
        .ok_or_else(|| PgError::internal("WAL frame payload length overflow"))?;
    let raw_len = (WAL_V2_FRAME_HEADER_LEN as u64)
        .checked_add(payload_len)
        .and_then(|n| n.checked_add(WAL_V2_FRAME_CRC_LEN as u64))
        .ok_or_else(|| PgError::internal("WAL frame size overflow"))?;
    let padded_len = align_up_4k(raw_len).ok_or_else(|| PgError::internal("WAL frame align overflow"))?;
    if padded_len > MAX_WAL_FRAME_BYTES {
        return Err(PgError::internal(format!(
            "WAL frame size {padded_len} exceeds MAX_WAL_FRAME_BYTES ({MAX_WAL_FRAME_BYTES})"
        )));
    }
    let total_usize = usize::try_from(padded_len).map_err(|_| PgError::internal("WAL frame too large"))?;
    let mut seen = BTreeSet::new();
    for (id, bytes) in &frame.pages {
        if id.is_none() || id.0 > frame.page_count {
            return Err(PgError::internal(format!(
                "WAL page id {} out of 1..={}",
                id.0, frame.page_count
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
    let mut buf = vec![0u8; total_usize];
    write_v2_header_fields(
        &mut buf,
        &V2FrameFields {
            frame_kind: WAL_V2_FRAME_COMMIT,
            wal_epoch,
            commit_seq: frame.commit_seq,
            directory_root: frame.directory_root,
            page_count: frame.page_count,
            feature_flags: frame.feature_flags,
            entry_count,
            payload_len,
            padded_len,
        },
    );
    let mut pos = WAL_V2_FRAME_HEADER_LEN;
    for (id, bytes) in &frame.pages {
        buf[pos..pos + ENTRY_ID_LEN].copy_from_slice(&id.0.to_le_bytes());
        buf[pos + ENTRY_ID_LEN..pos + ENTRY_ID_LEN + ps].copy_from_slice(bytes);
        pos += ENTRY_ID_LEN + ps;
    }
    let crc = crc32c::crc32c(&buf[..pos]);
    buf[pos..pos + WAL_V2_FRAME_CRC_LEN].copy_from_slice(&crc.to_le_bytes());
    Ok(buf)
}

pub(crate) struct V2FrameFields {
    pub(crate) frame_kind: u32,
    pub(crate) wal_epoch: u64,
    pub(crate) commit_seq: CommitSeq,
    pub(crate) directory_root: PageId,
    pub(crate) page_count: u64,
    pub(crate) feature_flags: u64,
    pub(crate) entry_count: u32,
    pub(crate) payload_len: u64,
    pub(crate) padded_len: u64,
}

pub(crate) fn write_v2_header_fields(buf: &mut [u8], f: &V2FrameFields) {
    buf[0..4].copy_from_slice(&WAL_V2_FRAME_MAGIC);
    buf[4..8].copy_from_slice(&f.frame_kind.to_le_bytes());
    buf[8..16].copy_from_slice(&f.wal_epoch.to_le_bytes());
    buf[16..24].copy_from_slice(&f.commit_seq.0.to_le_bytes());
    buf[24..32].copy_from_slice(&f.directory_root.0.to_le_bytes());
    buf[32..40].copy_from_slice(&f.page_count.to_le_bytes());
    buf[40..48].copy_from_slice(&f.feature_flags.to_le_bytes());
    buf[48..52].copy_from_slice(&f.entry_count.to_le_bytes());
    // reserved = 0 at 52..56
    buf[56..64].copy_from_slice(&f.payload_len.to_le_bytes());
    buf[64..72].copy_from_slice(&f.padded_len.to_le_bytes());
}

/// Validate 4 KiB frame alignment, magic, header length, and payload/CRC bounds,
/// returning the CRC byte offset.
pub(crate) fn validate_v2_frame_len(buf: &[u8]) -> Result<usize> {
    let flen = buf.len() as u64;
    if flen < WAL_ALIGN || !flen.is_multiple_of(WAL_ALIGN) {
        return Err(PgError::internal(format!(
            "PGW2 frame length {flen} is not a positive multiple of {WAL_ALIGN}"
        )));
    }
    if flen > MAX_WAL_FRAME_BYTES {
        return Err(PgError::internal(format!(
            "PGW2 frame length {flen} exceeds MAX_WAL_FRAME_BYTES ({MAX_WAL_FRAME_BYTES})"
        )));
    }
    if buf[0..4] != WAL_V2_FRAME_MAGIC {
        return Err(PgError::internal("PGW2 frame has bad magic"));
    }
    let padded_len = read_u64(buf, 64)?;
    if padded_len != flen {
        return Err(PgError::internal(format!(
            "PGW2 frame padded_len {padded_len} does not match buffer length {flen}"
        )));
    }
    let payload_len = read_u64(buf, 56)?;
    let crc_off = WAL_V2_FRAME_HEADER_LEN
        .checked_add(usize::try_from(payload_len).map_err(|_| PgError::internal("frame payload overflow"))?)
        .ok_or_else(|| PgError::internal("frame crc offset overflow"))?;
    if crc_off.checked_add(WAL_V2_FRAME_CRC_LEN).is_none_or(|end| end > buf.len()) {
        return Err(PgError::internal("PGW2 frame buffer shorter than payload + CRC"));
    }
    Ok(crc_off)
}

/// Validate a 4 KiB-aligned `PGW2` commit frame buffer in a single pass, verifying
/// `page_size`, alignment, `MAX_WAL_FRAME_BYTES`, magic, `frame_kind`, `reserved == 0`, header
/// `commit_seq`, `validate_frame_meta`, `entry_count`/`payload_len`/`page_size`, and
/// `align_up_4k == padded_len`. Returns the CRC byte offset.
pub(crate) fn validate_v2_commit_frame_buf(
    buf: &[u8],
    expected_seq: CommitSeq,
    page_size: u32,
) -> Result<usize> {
    if !is_valid_page_size(page_size) {
        return Err(PgError::internal(format!("invalid WAL page size {page_size}")));
    }
    let crc_off = validate_v2_frame_len(buf)?;
    let frame_kind = read_u32(buf, 4)?;
    if frame_kind != WAL_V2_FRAME_COMMIT {
        return Err(PgError::internal(format!(
            "PGW2 frame has invalid frame_kind {frame_kind}, expected {WAL_V2_FRAME_COMMIT}"
        )));
    }
    let reserved = read_u32(buf, 52)?;
    if reserved != 0 {
        return Err(PgError::internal(format!(
            "PGW2 frame has nonzero reserved field {reserved}"
        )));
    }
    let hdr_seq = CommitSeq(read_u64(buf, 16)?);
    if hdr_seq != expected_seq {
        return Err(PgError::internal(format!(
            "PGW2 frame header commit_seq {} does not match expected {}",
            hdr_seq.0, expected_seq.0
        )));
    }
    let directory_root = PageId(read_u64(buf, 24)?);
    let page_count = read_u64(buf, 32)?;
    let feature_flags = read_u64(buf, 40)?;
    validate_frame_meta(hdr_seq, directory_root, page_count, feature_flags)?;

    let entry_count = read_u32(buf, 48)?;
    let payload_len = read_u64(buf, 56)?;
    let padded_len = read_u64(buf, 64)?;
    let entry_size = (ENTRY_ID_LEN as u64)
        .checked_add(u64::from(page_size))
        .ok_or_else(|| PgError::internal("PGW2 entry size overflow"))?;
    let expected_payload = (entry_count as u64)
        .checked_mul(entry_size)
        .ok_or_else(|| PgError::internal("PGW2 payload length overflow"))?;
    if payload_len != expected_payload {
        return Err(PgError::internal(format!(
            "PGW2 frame payload_len {payload_len} does not match expected {expected_payload} for {entry_count} entries of page_size {page_size}"
        )));
    }
    let expected_padded = (WAL_V2_FRAME_HEADER_LEN as u64)
        .checked_add(expected_payload)
        .and_then(|n| n.checked_add(WAL_V2_FRAME_CRC_LEN as u64))
        .and_then(align_up_4k);
    if expected_padded != Some(padded_len) {
        return Err(PgError::internal(format!(
            "PGW2 frame padded_len {padded_len} does not match aligned length {expected_padded:?}"
        )));
    }
    Ok(crc_off)
}

/// Rewrite `wal_epoch` and recompute `frame_crc32c` on a pre-validated `PGW2` commit frame.
pub(crate) fn restamp_v2_frame_epoch(buf: &mut [u8], crc_off: usize, wal_epoch: u64) {
    buf[8..16].copy_from_slice(&wal_epoch.to_le_bytes());
    let crc = crc32c::crc32c(&buf[..crc_off]);
    buf[crc_off..crc_off + WAL_V2_FRAME_CRC_LEN].copy_from_slice(&crc.to_le_bytes());
}

/// Result of probing an open micro-WAL file once (`file.len()` + header read(s)).
pub(crate) enum WalSlotProbe {
    V1,
    V2 {
        file_bytes: u64,
        slot_a: Box<[u8; WAL_ALIGN as usize]>,
        slot_b: Box<[u8; WAL_ALIGN as usize]>,
    },
}

/// Probe an open micro-WAL file once, checking Slot B when Slot A's magic is corrupt on a
/// `PGAWAL02`-sized file.
pub(crate) fn probe_wal_slots(file: &dyn FileIo, path: &Path) -> Result<WalSlotProbe> {
    let file_bytes = file.len().map_err(|e| error::read_failed(path, &e))?;
    if file_bytes < 8 {
        return Err(error::corrupt(format!(
            "micro-WAL \"{}\" is truncated: {file_bytes} bytes (magic needs 8)",
            path.display()
        )));
    }
    if file_bytes < WAL_V2_RING_OFFSET {
        let mut magic = [0u8; 8];
        file.read_exact_at(0, &mut magic)
            .map_err(|e| error::read_failed(path, &e))?;
        if magic == WAL_MAGIC {
            return Ok(WalSlotProbe::V1);
        }
        if magic == WAL_V2_MAGIC {
            return Err(error::corrupt(format!(
                "PGAWAL02 micro-WAL \"{}\" is truncated: {file_bytes} bytes (headers need {WAL_V2_RING_OFFSET})",
                path.display()
            )));
        }
        return Err(error::corrupt("micro-WAL header has bad magic"));
    }
    let mut slot_a = Box::new([0u8; WAL_ALIGN as usize]);
    file.read_exact_at(WAL_V2_SLOT_A_OFFSET, &mut *slot_a)
        .map_err(|e| error::read_failed(path, &e))?;
    if slot_a[0..8] == WAL_MAGIC {
        return Ok(WalSlotProbe::V1);
    }
    let mut slot_b = Box::new([0u8; WAL_ALIGN as usize]);
    file.read_exact_at(WAL_V2_SLOT_B_OFFSET, &mut *slot_b)
        .map_err(|e| error::read_failed(path, &e))?;
    if slot_a[0..8] != WAL_V2_MAGIC && slot_b[0..8] != WAL_V2_MAGIC {
        return Err(error::corrupt("micro-WAL header has bad magic"));
    }
    Ok(WalSlotProbe::V2 { file_bytes, slot_a, slot_b })
}

/// Peek `PGAWAL02` ring metadata from an open micro-WAL sidecar without validating frames.
/// Returns `Ok(None)` for `PGAWAL01` sidecars. Checks Slot B when Slot A is corrupt on a
/// `PGAWAL02`-sized file.
pub fn peek_wal_ring_meta(file: &dyn FileIo, path: &Path) -> Result<Option<WalRingMeta>> {
    match probe_wal_slots(file, path)? {
        WalSlotProbe::V1 => Ok(None),
        WalSlotProbe::V2 { slot_a, slot_b, .. } => {
            let (_slot, hdr) = choose_v2_slot(&slot_a, &slot_b)?;
            Ok(Some(hdr.ring_meta()))
        }
    }
}

/// Internal recovery state carried into `WalRing::open`.
pub(crate) struct V2RecoveryState {
    pub(crate) active_slot: usize,
    pub(crate) header: WalV2Header,
    pub(crate) write_cursor: u64,
    pub(crate) active_epoch: u64,
    pub(crate) wrapped: bool,
    pub(crate) last_commit_seq: CommitSeq,
    pub(crate) uncheckpointed_bytes: u64,
}

/// Read and validate a `PGAWAL02` ring file against `(expected_sb, expected_page_generation)`.
pub(crate) fn read_v2_recovery(
    file: &dyn FileIo,
    path: &Path,
    expected_sb: &Superblock,
    expected_page_generation: u64,
) -> Result<(WalRecoveryReport, V2RecoveryState)> {
    let file_bytes = file.len().map_err(|e| error::read_failed(path, &e))?;
    if file_bytes < WAL_V2_RING_OFFSET {
        return Err(error::corrupt(format!(
            "PGAWAL02 \"{}\" is truncated: {file_bytes} bytes (header slots need {WAL_V2_RING_OFFSET})",
            path.display()
        )));
    }
    let mut slot_a = [0u8; WAL_ALIGN as usize];
    let mut slot_b = [0u8; WAL_ALIGN as usize];
    file.read_exact_at(WAL_V2_SLOT_A_OFFSET, &mut slot_a)
        .map_err(|e| error::read_failed(path, &e))?;
    file.read_exact_at(WAL_V2_SLOT_B_OFFSET, &mut slot_b)
        .map_err(|e| error::read_failed(path, &e))?;
    read_v2_recovery_with_slots(file, path, expected_sb, expected_page_generation, file_bytes, &slot_a, &slot_b)
}

/// Validate pre-read `PGAWAL02` header slots and recover committed ring frames.
pub(crate) fn read_v2_recovery_with_slots(
    file: &dyn FileIo,
    path: &Path,
    expected_sb: &Superblock,
    expected_page_generation: u64,
    file_bytes: u64,
    slot_a: &[u8; WAL_ALIGN as usize],
    slot_b: &[u8; WAL_ALIGN as usize],
) -> Result<(WalRecoveryReport, V2RecoveryState)> {
    let (active_slot, header) = choose_v2_slot(slot_a, slot_b)?;
    let v1_hdr = header.as_v1_header();
    v1_hdr.validate_against(expected_sb, expected_page_generation)?;

    let required_len = WAL_V2_RING_OFFSET
        .checked_add(header.ring_capacity)
        .ok_or_else(|| error::corrupt("PGAWAL02 ring_capacity overflows file offset"))?;
    if file_bytes < required_len {
        return Err(error::corrupt(format!(
            "PGAWAL02 \"{}\" is truncated: {file_bytes} bytes (expected at least {required_len})",
            path.display()
        )));
    }

    let ps = header.page_size as usize;
    let entry_size = (ENTRY_ID_LEN + ps) as u64;
    let mut cursor = header.head_offset;
    let mut expected_epoch = header.wal_epoch;
    let mut prev_seq = header.base_commit_seq;
    let mut wrapped = false;
    let mut uncheckpointed_bytes = 0u64;
    let mut frames = Vec::new();
    let mut stop_reason = None;

    loop {
        if wrapped && cursor >= header.head_offset {
            break;
        }
        let ring_rem = header.ring_capacity.saturating_sub(cursor);
        if ring_rem < (WAL_V2_FRAME_HEADER_LEN + WAL_V2_FRAME_CRC_LEN) as u64 {
            stop_reason = Some(format!("torn ring tail at cursor {cursor} ({ring_rem} bytes)"));
            break;
        }
        let mut fhdr = [0u8; WAL_V2_FRAME_HEADER_LEN];
        file.read_exact_at(WAL_V2_RING_OFFSET + cursor, &mut fhdr)
            .map_err(|e| error::read_failed(path, &e))?;
        if fhdr[0..4] != WAL_V2_FRAME_MAGIC {
            // Zeroed/unwritten tail is normal when no more frames follow; report non-zero magic.
            if !fhdr.iter().all(|&b| b == 0) {
                stop_reason = Some(format!("bad PGW2 frame magic at cursor {cursor}"));
            }
            break;
        }
        let frame_kind = read_u32(&fhdr, 4)?;
        let frame_epoch = read_u64(&fhdr, 8)?;
        let commit_seq = CommitSeq(read_u64(&fhdr, 16)?);
        let directory_root = PageId(read_u64(&fhdr, 24)?);
        let page_count = read_u64(&fhdr, 32)?;
        let feature_flags = read_u64(&fhdr, 40)?;
        let entry_count = read_u32(&fhdr, 48)?;
        let reserved = read_u32(&fhdr, 52)?;
        let payload_len = read_u64(&fhdr, 56)?;
        let padded_len = read_u64(&fhdr, 64)?;

        if reserved != 0 {
            stop_reason = Some(format!("nonzero PGW2 reserved field at cursor {cursor}"));
            break;
        }
        if frame_epoch != expected_epoch {
            // A stale prior-epoch frame sitting right at head_offset is a normal clean end
            // after a zero-rename checkpoint header advance (which bumps wal_epoch without
            // zeroing prior ring slots). Corrupt (0) or future-epoch frames, or mismatches
            // after valid frames / wrapping, remain corruption.
            if !wrapped && cursor == header.head_offset && frame_epoch > 0 && frame_epoch < expected_epoch {
                break;
            }
            stop_reason = Some(format!(
                "PGW2 epoch mismatch at cursor {cursor}: got {frame_epoch}, expected {expected_epoch}"
            ));
            break;
        }
        if padded_len < WAL_ALIGN
            || !padded_len.is_multiple_of(WAL_ALIGN)
            || padded_len > ring_rem
            || padded_len > MAX_WAL_FRAME_BYTES
        {
            stop_reason = Some(format!("invalid PGW2 padded_len {padded_len} at cursor {cursor}"));
            break;
        }
        if wrapped && cursor.saturating_add(padded_len) > header.head_offset {
            stop_reason = Some(format!(
                "PGW2 frame at cursor {cursor} crosses head_offset {}",
                header.head_offset
            ));
            break;
        }
        match frame_kind {
            WAL_V2_FRAME_WRAP_PAD => {
                if entry_count != 0 || payload_len != 0 || padded_len != WAL_ALIGN {
                    stop_reason = Some(format!("malformed WrapPad frame at cursor {cursor}"));
                    break;
                }
                if commit_seq < prev_seq {
                    stop_reason = Some(format!(
                        "non-monotonic WrapPad commit_seq {} after {} at cursor {cursor}",
                        commit_seq.0, prev_seq.0
                    ));
                    break;
                }
                let mut crc_buf = [0u8; WAL_V2_FRAME_CRC_LEN];
                file.read_exact_at(
                    WAL_V2_RING_OFFSET + cursor + WAL_V2_FRAME_HEADER_LEN as u64,
                    &mut crc_buf,
                )
                .map_err(|e| error::read_failed(path, &e))?;
                let stored = u32::from_le_bytes(crc_buf);
                let computed = crc32c::crc32c(&fhdr);
                if stored != computed {
                    stop_reason = Some(format!(
                        "WrapPad CRC32C mismatch at cursor {cursor}: stored 0x{stored:08x}, computed 0x{computed:08x}"
                    ));
                    break;
                }
                let Some(next_epoch) = expected_epoch.checked_add(1) else {
                    stop_reason = Some("wal_epoch overflow on WrapPad".to_string());
                    break;
                };
                expected_epoch = next_epoch;
                cursor = 0;
                wrapped = true;
            }
            WAL_V2_FRAME_COMMIT => {
                let Some(expected_payload) = (entry_count as u64).checked_mul(entry_size) else {
                    stop_reason = Some(format!("PGW2 payload overflow at cursor {cursor}"));
                    break;
                };
                let expected_padded = (WAL_V2_FRAME_HEADER_LEN as u64)
                    .checked_add(expected_payload)
                    .and_then(|n| n.checked_add(WAL_V2_FRAME_CRC_LEN as u64))
                    .and_then(align_up_4k);
                if payload_len != expected_payload || expected_padded != Some(padded_len) {
                    stop_reason = Some(format!("PGW2 length mismatch at cursor {cursor}"));
                    break;
                }
                if let Err(e) = validate_frame_meta(commit_seq, directory_root, page_count, feature_flags) {
                    stop_reason = Some(format!("{} at cursor {cursor}", e.message));
                    break;
                }
                if commit_seq <= prev_seq {
                    stop_reason = Some(format!(
                        "non-monotonic commit_seq {} after {} at cursor {cursor}",
                        commit_seq.0, prev_seq.0
                    ));
                    break;
                }
                let body_len = match usize::try_from(payload_len + WAL_V2_FRAME_CRC_LEN as u64) {
                    Ok(n) => n,
                    Err(_) => {
                        stop_reason = Some(format!("PGW2 body size overflow at cursor {cursor}"));
                        break;
                    }
                };
                let mut body = vec![0u8; body_len];
                file.read_exact_at(
                    WAL_V2_RING_OFFSET + cursor + WAL_V2_FRAME_HEADER_LEN as u64,
                    &mut body,
                )
                .map_err(|e| error::read_failed(path, &e))?;
                let crc_off = body.len() - WAL_V2_FRAME_CRC_LEN;
                let stored = read_u32(&body, crc_off)?;
                let computed = crc32c::crc32c_append(crc32c::crc32c(&fhdr), &body[..crc_off]);
                if stored != computed {
                    stop_reason = Some(format!(
                        "PGW2 frame CRC32C mismatch at cursor {cursor}: stored 0x{stored:08x}, computed 0x{computed:08x}"
                    ));
                    break;
                }
                let pages = match decode_entries(&body[..crc_off], entry_count, ps, page_count) {
                    Ok(p) => p,
                    Err(reason) => {
                        stop_reason = Some(format!("{reason} at cursor {cursor}"));
                        break;
                    }
                };
                prev_seq = commit_seq;
                cursor += padded_len;
                uncheckpointed_bytes = uncheckpointed_bytes.saturating_add(padded_len);
                if commit_seq > expected_sb.commit_seq {
                    frames.push(WalCommitFrame {
                        commit_seq,
                        directory_root,
                        page_count,
                        feature_flags,
                        pages,
                    });
                }
            }
            _ => {
                stop_reason = Some(format!("unknown PGW2 frame_kind {frame_kind} at cursor {cursor}"));
                break;
            }
        }
    }

    let report = WalRecoveryReport {
        header: v1_hdr,
        frames,
        valid_bytes: WAL_V2_RING_OFFSET + cursor,
        file_bytes,
        truncated_tail: stop_reason.is_some(),
        stop_reason,
        ring_meta: Some(header.ring_meta()),
    };
    let state = V2RecoveryState {
        active_slot,
        header,
        write_cursor: cursor,
        active_epoch: expected_epoch,
        wrapped,
        last_commit_seq: prev_seq,
        uncheckpointed_bytes,
    };
    Ok((report, state))
}

