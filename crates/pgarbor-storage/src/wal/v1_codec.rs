//! `PGAWAL01` header/frame codec and sequential frame-stream recovery reader.

use super::{
    WAL_FRAME_CRC_LEN, WAL_FRAME_HEADER_LEN, WAL_FRAME_MAGIC, WAL_HEADER_LEN, WAL_MAGIC,
};
use super::super::{
    decode_entries, read_u32, read_u64, validate_frame_meta, WalCommitFrame, WalHeader,
    WalRecoveryReport, ENTRY_ID_LEN, MAX_WAL_FRAME_BYTES,
};
use crate::error;
use crate::format::consts::is_valid_page_size;
use crate::format::superblock::Superblock;
use crate::io::FileIo;
use pgarbor_common::{CommitSeq, DatabaseUuid, PageId, PgError, Result};
use std::collections::BTreeSet;
use std::path::Path;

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
