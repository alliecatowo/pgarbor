//! Recovery and slot-probing helpers for the `PGAWAL02` ring-buffer micro-WAL.

use std::path::Path;

use pgarbor_common::{CommitSeq, PageId, Result};

use super::{
    align_up_4k, choose_v2_slot, WalV2Header, WAL_ALIGN, WAL_V2_FRAME_COMMIT,
    WAL_V2_FRAME_CRC_LEN, WAL_V2_FRAME_HEADER_LEN, WAL_V2_FRAME_MAGIC, WAL_V2_FRAME_WRAP_PAD,
    WAL_V2_MAGIC, WAL_V2_RING_OFFSET, WAL_V2_SLOT_A_OFFSET, WAL_V2_SLOT_B_OFFSET,
};
use crate::error;
use crate::format::superblock::Superblock;
use crate::io::FileIo;
use crate::wal::{
    decode_entries, read_u32, read_u64, validate_frame_meta, WalCommitFrame, WalRecoveryReport,
    WalRingMeta, ENTRY_ID_LEN, MAX_WAL_FRAME_BYTES, WAL_MAGIC,
};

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
