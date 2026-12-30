//! Restore and point-in-time recovery (PITR) from `.pgbak` backups and `.pgarc` archives.

use super::command::{diverged_error, validate_lineage};
use super::ops::{read_archive_manifest, read_backup_manifest};
use super::stream::{
    consume_page_records, decode_archive_header, decode_backup_header, ensure_backup_unencrypted,
    read_meta_and_sb, SeqReader,
};
use super::{
    ArchiveSegmentMeta, BackupKind, BackupManifestMeta, RestoreOptions, RestoreReport,
    SourceIdentity, WriterEntry, BACKUP_TEMP_SUFFIX, LSN_STEP, STREAM_HEADER_LEN,
};
use crate::container::options::{SyncMode, VerifyLevel};
use crate::error;
use crate::format::consts::{
    file_len_for, slot_offset, FEATURE_ENCRYPTED_PAGES, SUPERBLOCK_SLOT_SIZE,
};
use crate::format::superblock::{choose_slot, SlotStatus, Superblock};
use crate::io::{parent_dir, sibling_path, FileIo, LockMode, OpenMode, Vfs};
use crate::roots::RootResolver;
use pgarbor_common::{PgError, Result, SqlState};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

struct RestoreState {
    sb: Superblock,
    meta: BackupManifestMeta,
    page_count: u64,
    page_size: u32,
    pages_applied: u64,
    inc_applied: usize,
    arc_applied: usize,
    lineage_map: BTreeMap<(u64, u64), WriterEntry>,
}

/// Rebuild a verified `.pga` file from a full backup, optional incremental backup chain, and
/// optional `.pgarc` archive segments up to `opts.target` (PITR).
///
/// The destination is written to a temp file, verified with `doctor::verify::verify_file` at
/// `opts.verify` using `resolver`, and atomically published only if verification passes.
pub fn restore_from_backups(
    vfs: Arc<dyn Vfs>,
    dest: &Path,
    full_backup: &Path,
    incrementals: &[PathBuf],
    archives: &[PathBuf],
    resolver: &dyn RootResolver,
    opts: &RestoreOptions,
) -> Result<RestoreReport> {
    ensure_backup_unencrypted(vfs.is_encrypted())?;
    if !opts.overwrite && vfs.exists(dest).map_err(|e| error::open_failed(dest, &e))? {
        return Err(error::open_failed(
            dest,
            &std::io::Error::from(std::io::ErrorKind::AlreadyExists),
        ));
    }

    // Validate the full backup header first so target checks fail before creating output files.
    let (full_hdr, full_meta, full_sb) = read_backup_manifest(vfs.as_ref(), full_backup)?;
    ensure_backup_unencrypted((full_sb.feature_flags & FEATURE_ENCRYPTED_PAGES) != 0)?;
    if full_hdr.kind != BackupKind::Full {
        return Err(error::corrupt(format!(
            "base backup \"{}\" is not a full backup",
            full_backup.display()
        )));
    }
    if let Some(target) = opts.target
        && !target.allows(full_meta.commit_seq, full_meta.commit_lsn, full_meta.created_unix_ms)
    {
        return Err(PgError::new(
            SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
            "recovery target is earlier than the base full backup",
        ));
    }

    // Pre-read archive manifests so segments can be applied in commit order.
    let mut ordered_archives: Vec<(u64, u64, PathBuf)> = Vec::with_capacity(archives.len());
    for seg_path in archives {
        let (hdr, _meta, seg_sb) = read_archive_manifest(vfs.as_ref(), seg_path)?;
        ensure_backup_unencrypted((seg_sb.feature_flags & FEATURE_ENCRYPTED_PAGES) != 0)?;
        ordered_archives.push((hdr.from_commit_seq, hdr.to_commit_seq, seg_path.clone()));
    }
    ordered_archives.sort_by_key(|(from, to, _)| (*from, *to));

    let tmp = sibling_path(dest, BACKUP_TEMP_SUFFIX);
    let out_file = vfs
        .open(&tmp, OpenMode::CreateNew)
        .map_err(|e| error::open_failed(&tmp, &e))?;

    let build = build_restored_file(
        vfs.as_ref(),
        full_backup,
        incrementals,
        &ordered_archives,
        out_file.as_ref(),
        &tmp,
        opts,
    );

    let (final_sb, pages_applied, file_len, incrementals_applied, archives_applied) = match build {
        Ok(v) => v,
        Err(e) => {
            drop(out_file);
            let _ = vfs.remove_file(&tmp);
            return Err(e);
        }
    };
    drop(out_file);

    // Verify rebuilt container before publishing it at `dest`.
    if opts.verify != VerifyLevel::None {
        let report = crate::doctor::verify::verify_file(vfs.clone(), &tmp, resolver, opts.verify)?;
        if !report.is_ok() {
            let first_msg = report
                .errors()
                .next()
                .map(|i| i.message.as_str())
                .unwrap_or("unknown verification error");
            let _ = vfs.remove_file(&tmp);
            return Err(error::corrupt(format!(
                "restored database failed verification: {first_msg}"
            )));
        }
    }

    publish_restored_file(vfs.as_ref(), &tmp, dest, opts)?;

    Ok(RestoreReport {
        path: dest.to_path_buf(),
        db_uuid: final_sb.db_uuid,
        commit_seq: final_sb.commit_seq.0,
        commit_lsn: final_sb.commit_seq.0.saturating_mul(LSN_STEP),
        page_count: final_sb.page_count,
        page_size: final_sb.page_size,
        page_generation: full_meta.page_generation,
        pages_applied,
        incrementals_applied,
        archives_applied,
        file_len,
        verified: opts.verify,
    })
}

fn build_restored_file(
    vfs: &dyn Vfs,
    full_backup: &Path,
    incrementals: &[PathBuf],
    ordered_archives: &[(u64, u64, PathBuf)],
    out_file: &dyn FileIo,
    tmp: &Path,
    opts: &RestoreOptions,
) -> Result<(Superblock, u64, u64, usize, usize)> {
    out_file.try_lock(LockMode::Exclusive).map_err(|e| {
        if e.kind() == std::io::ErrorKind::WouldBlock {
            error::locked(tmp)
        } else {
            error::open_failed(tmp, &e)
        }
    })?;

    let (cur_sb, cur_meta, pages_applied) =
        apply_backup_file(vfs, full_backup, out_file, tmp, None)?;
    // Track cumulative writer lineage as each step is applied.
    let mut lineage_map: BTreeMap<(u64, u64), WriterEntry> = BTreeMap::new();
    for e in &cur_meta.lineage {
        lineage_map.insert((e.start_commit_seq, e.end_commit_seq), *e);
    }
    let mut state = RestoreState {
        page_count: cur_sb.page_count,
        page_size: cur_sb.page_size,
        sb: cur_sb,
        meta: cur_meta,
        pages_applied,
        inc_applied: 0,
        arc_applied: 0,
        lineage_map,
    };

    let target_reached = apply_incrementals(vfs, incrementals, out_file, tmp, opts, &mut state)?;
    if !target_reached {
        apply_archives(vfs, ordered_archives, out_file, tmp, opts, &mut state)?;
    }

    let final_len = finalize_restored_file(out_file, tmp, &state.sb, opts.sync)?;
    Ok((state.sb, state.pages_applied, final_len, state.inc_applied, state.arc_applied))
}

fn apply_incrementals(
    vfs: &dyn Vfs,
    incrementals: &[PathBuf],
    out_file: &dyn FileIo,
    tmp: &Path,
    opts: &RestoreOptions,
    state: &mut RestoreState,
) -> Result<bool> {
    for inc_path in incrementals {
        let (inc_hdr, inc_meta, inc_sb) = read_backup_manifest(vfs, inc_path)?;
        ensure_backup_unencrypted((inc_sb.feature_flags & FEATURE_ENCRYPTED_PAGES) != 0)?;
        if inc_hdr.kind != BackupKind::Incremental {
            return Err(error::corrupt(format!(
                "\"{}\" is not an incremental backup",
                inc_path.display()
            )));
        }
        if inc_meta.db_uuid != state.meta.db_uuid {
            return Err(diverged_error(
                format!("incremental backup \"{}\" belongs to a different database", inc_path.display()),
                "Only apply incremental backups from the same lineage.",
            ));
        }
        if inc_meta.page_generation != state.meta.page_generation {
            return Err(diverged_error(
                format!(
                    "incremental backup \"{}\" page generation {} does not match base generation {}",
                    inc_path.display(),
                    inc_meta.page_generation,
                    state.meta.page_generation
                ),
                "Use a full backup taken after compaction.",
            ));
        }
        if let Some(target) = opts.target
            && !target.allows(inc_meta.commit_seq, inc_meta.commit_lsn, inc_meta.created_unix_ms)
        {
            return Ok(true);
        }
        if inc_meta.base_commit_seq != state.meta.commit_seq
            || inc_meta.base_page_count != state.page_count
        {
            return Err(diverged_error(
                format!(
                    "incremental backup \"{}\" expects base (commit {}, page_count {}), but current state is (commit {}, page_count {})",
                    inc_path.display(),
                    inc_meta.base_commit_seq,
                    inc_meta.base_page_count,
                    state.meta.commit_seq,
                    state.page_count
                ),
                "Apply incremental backups in exact chain order with no gaps.",
            ));
        }
        if let Some(expected_writer) = inc_meta.base_writer_id
            && expected_writer != state.meta.writer_id
        {
            return Err(diverged_error(
                format!(
                    "incremental backup \"{}\" expects base writer {}, but current state has writer {}",
                    inc_path.display(),
                    expected_writer.to_hex(),
                    state.meta.writer_id.to_hex()
                ),
                "Do not mix incremental backups from diverged histories.",
            ));
        }
        let (next_sb, next_meta, applied) =
            apply_backup_file(vfs, inc_path, out_file, tmp, Some(state.page_size))?;
        state.sb = next_sb;
        state.meta = next_meta;
        state.page_count = state.sb.page_count;
        state.pages_applied += applied;
        state.inc_applied += 1;
        for e in &state.meta.lineage {
            state.lineage_map.insert((e.start_commit_seq, e.end_commit_seq), *e);
        }
    }
    Ok(false)
}

fn apply_archives(
    vfs: &dyn Vfs,
    ordered_archives: &[(u64, u64, PathBuf)],
    out_file: &dyn FileIo,
    tmp: &Path,
    opts: &RestoreOptions,
    state: &mut RestoreState,
) -> Result<()> {
    for (_from_seq, to_seq, seg_path) in ordered_archives {
        let (hdr, meta, _sb) = read_archive_manifest(vfs, seg_path)?;
        if meta.db_uuid != state.meta.db_uuid {
            return Err(diverged_error(
                format!("archive segment \"{}\" belongs to a different database", seg_path.display()),
                "Remove segments belonging to other databases.",
            ));
        }
        if meta.page_generation != state.meta.page_generation {
            return Err(diverged_error(
                format!(
                    "archive segment \"{}\" page generation {} does not match restored generation {}",
                    seg_path.display(),
                    meta.page_generation,
                    state.meta.page_generation
                ),
                "Do not apply archive segments across a compaction boundary.",
            ));
        }
        if *to_seq <= state.meta.commit_seq {
            continue;
        }
        if let Some(target) = opts.target
            && !target.allows(meta.to_commit_seq, meta.commit_lsn, meta.created_unix_ms)
        {
            break;
        }
        if hdr.from_commit_seq > state.meta.commit_seq {
            return Err(diverged_error(
                format!(
                    "archive gap before \"{}\": segment starts at commit {}, restored state is at commit {}",
                    seg_path.display(),
                    hdr.from_commit_seq,
                    state.meta.commit_seq
                ),
                "Provide all intermediate .pgarc segments.",
            ));
        }
        if hdr.from_page_count > state.page_count {
            return Err(diverged_error(
                format!(
                    "archive page gap before \"{}\": segment starts after page {}, restored state ends at page {}",
                    seg_path.display(),
                    hdr.from_page_count,
                    state.page_count
                ),
                "Provide all intermediate .pgarc segments.",
            ));
        }
        // Check lineage continuity when the segment carries a writer id.
        if !state.meta.writer_id.is_zero() && !meta.writer_id.is_zero() {
            let seg_identity = SourceIdentity {
                db_uuid: meta.db_uuid,
                page_generation: meta.page_generation,
                writer_id: meta.writer_id,
                commit_seq: meta.to_commit_seq,
                lineage: meta.lineage.clone(),
            };
            validate_lineage(
                &seg_identity,
                state.meta.db_uuid,
                state.meta.page_generation,
                &state.meta.writer_id,
                state.meta.commit_seq,
            )?;
        }
        let (next_sb, next_meta, applied) =
            apply_archive_file(vfs, seg_path, out_file, tmp, state.page_size)?;
        state.sb = next_sb;
        state.meta.commit_seq = next_meta.to_commit_seq;
        state.meta.commit_lsn = next_meta.commit_lsn;
        state.meta.writer_id = next_meta.writer_id;
        state.meta.created_unix_ms = next_meta.created_unix_ms;
        state.page_count = state.sb.page_count;
        state.pages_applied += applied;
        state.arc_applied += 1;
    }
    Ok(())
}

fn finalize_restored_file(
    out_file: &dyn FileIo,
    tmp: &Path,
    sb: &Superblock,
    sync: SyncMode,
) -> Result<u64> {
    // Finalize file length and dual superblock slots.
    let final_len = file_len_for(sb.page_size, sb.page_count);
    out_file
        .set_len(final_len)
        .map_err(|e| error::truncate_failed(tmp, final_len, &e))?;
    if sync == SyncMode::Full {
        out_file
            .sync_data()
            .map_err(|e| error::fsync_failed(tmp, &e))?;
    }
    let slot0 = sb.encode()?;
    out_file
        .write_all_at(slot_offset(0), &slot0)
        .map_err(|e| error::write_failed(tmp, &e))?;
    let zeros = vec![0u8; SUPERBLOCK_SLOT_SIZE];
    out_file
        .write_all_at(slot_offset(1), &zeros)
        .map_err(|e| error::write_failed(tmp, &e))?;
    if sync == SyncMode::Full {
        out_file
            .sync_all()
            .map_err(|e| error::fsync_failed(tmp, &e))?;
    }
    Ok(final_len)
}

fn publish_restored_file(
    vfs: &dyn Vfs,
    tmp: &Path,
    dest: &Path,
    opts: &RestoreOptions,
) -> Result<()> {
    // Re-check file identity isn't clobbered and atomically publish `dest`.
    if opts.overwrite {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(host_dest) = vfs.host_path(dest)
            && let Ok(meta) = std::fs::symlink_metadata(&host_dest)
            && meta.is_dir()
        {
            let _ = vfs.remove_file(tmp);
            return Err(error::rename_failed(
                tmp,
                dest,
                &std::io::Error::from(std::io::ErrorKind::IsADirectory),
            ));
        }
        // Trade-off: unlinking stale sidecars before renaming means a failed rename or crash
        // between this unlink and the rename discards un-checkpointed `.wal` frames of the old
        // database being overwritten. That is accepted for an explicit `overwrite = true` restore
        // because it ensures a crash right after rename cannot pair the newly published database
        // with the old `.wal`.
        if let Err(e) = remove_stale_wal_files(vfs, dest, opts.sync) {
            let _ = vfs.remove_file(tmp);
            return Err(e);
        }
    }
    let pub_res = if opts.overwrite {
        vfs.rename(tmp, dest)
    } else {
        vfs.rename_noreplace(tmp, dest)
    };
    if let Err(e) = pub_res {
        let _ = vfs.remove_file(tmp);
        return Err(if e.kind() == std::io::ErrorKind::AlreadyExists {
            error::open_failed(dest, &e)
        } else {
            error::rename_failed(tmp, dest, &e)
        });
    }
    // Mandatory second sweep (errors propagate) in case a sidecar appeared during the rename window.
    remove_stale_wal_files(vfs, dest, opts.sync)?;
    Ok(())
}

fn remove_stale_wal_files(vfs: &dyn Vfs, dest: &Path, sync: SyncMode) -> Result<()> {
    for stale in [crate::wal::wal_path_for(dest), crate::wal::wal_tmp_path_for(dest)] {
        match vfs.remove_file(&stale) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(PgError::io(
                    &format!("could not remove stale WAL file \"{}\"", stale.display()),
                    &e,
                ));
            }
        }
    }
    if sync == SyncMode::Full {
        let dir = parent_dir(dest);
        vfs.sync_dir(&dir).map_err(|e| error::fsync_failed(&dir, &e))?;
    }
    Ok(())
}

fn apply_backup_file(
    vfs: &dyn Vfs,
    src_path: &Path,
    out_file: &dyn FileIo,
    out_path: &Path,
    expected_page_size: Option<u32>,
) -> Result<(Superblock, BackupManifestMeta, u64)> {
    let file = vfs
        .open(src_path, OpenMode::ReadOnly)
        .map_err(|e| error::open_failed(src_path, &e))?;
    let total_len = file.len().map_err(|e| error::read_failed(src_path, &e))?;
    let mut r = SeqReader { file: file.as_ref(), path: src_path, pos: 0, total_len };
    let mut hdr_buf = [0u8; STREAM_HEADER_LEN];
    r.read_exact(&mut hdr_buf)?;
    let hdr = decode_backup_header(&hdr_buf)?;
    if let Some(ps) = expected_page_size
        && hdr.page_size != ps
    {
        return Err(error::corrupt(format!(
            "backup \"{}\" page size {} does not match base page size {ps}",
            src_path.display(),
            hdr.page_size
        )));
    }
    let (meta, sb) = read_meta_and_sb::<BackupManifestMeta>(&mut r, src_path)?;
    let applied = consume_page_records(
        &mut r,
        hdr.page_size,
        hdr.base_page_count,
        hdr.target_page_count,
        sb.commit_seq,
        Some((out_file, out_path)),
    )?;
    // Verify superblock matches chosen slot rules on its own.
    let encoded = sb.encode()?;
    let decoded = Superblock::decode(&encoded)?;
    let _ = choose_slot(out_path, &[decoded, SlotStatus::Empty])?;
    Ok((sb, meta, applied))
}

fn apply_archive_file(
    vfs: &dyn Vfs,
    src_path: &Path,
    out_file: &dyn FileIo,
    out_path: &Path,
    expected_page_size: u32,
) -> Result<(Superblock, ArchiveSegmentMeta, u64)> {
    let file = vfs
        .open(src_path, OpenMode::ReadOnly)
        .map_err(|e| error::open_failed(src_path, &e))?;
    let total_len = file.len().map_err(|e| error::read_failed(src_path, &e))?;
    let mut r = SeqReader { file: file.as_ref(), path: src_path, pos: 0, total_len };
    let mut hdr_buf = [0u8; STREAM_HEADER_LEN];
    r.read_exact(&mut hdr_buf)?;
    let hdr = decode_archive_header(&hdr_buf)?;
    if hdr.page_size != expected_page_size {
        return Err(error::corrupt(format!(
            "archive \"{}\" page size {} does not match base page size {expected_page_size}",
            src_path.display(),
            hdr.page_size
        )));
    }
    let (meta, sb) = read_meta_and_sb::<ArchiveSegmentMeta>(&mut r, src_path)?;
    let applied = consume_page_records(
        &mut r,
        hdr.page_size,
        hdr.from_page_count,
        hdr.to_page_count,
        sb.commit_seq,
        Some((out_file, out_path)),
    )?;
    Ok((sb, meta, applied))
}
