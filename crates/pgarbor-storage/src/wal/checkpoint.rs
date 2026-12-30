//! Micro-WAL checkpoint folding, frame metadata/entry validation, sync, and LE integer helpers.

use super::{wal_enc_error, WalCommitFrame, ENTRY_ID_LEN};
use crate::container::handle::ContainerState;
use crate::container::Container;
use crate::error;
use crate::format::consts::{FEATURE_ENCRYPTED_PAGES, FEATURE_REQUIRED_MASK, KNOWN_FEATURES};
use crate::format::page::decode_page;
use crate::format::superblock::Superblock;
use crate::io::{FileIo, Vfs, WalSyncMethod};
use pgarbor_common::{CommitSeq, PageId, PgError, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;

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
