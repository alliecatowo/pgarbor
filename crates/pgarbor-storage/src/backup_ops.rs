//! Public manifest inspection, verification, and backup/archive writers.

use super::command::{diverged_error, validate_lineage};
use super::stream::{
    atomic_write_file, consume_page_records, decode_archive_header, decode_backup_header,
    encode_archive_header, encode_backup_header, ensure_backup_unencrypted, is_snapshot_encrypted,
    read_meta_and_sb, write_meta_and_sb, write_page_tail, SeqReader, SeqWriter,
};
use super::{
    read_source_identity, ActiveBackupGuard, ArchiveHeader, ArchiveReport, ArchiveSegmentMeta,
    BackupHeader, BackupKind, BackupManifestMeta, BackupOptions, BackupReport, WriterId,
    BACKUP_FORMAT_VERSION, LSN_STEP, STREAM_HEADER_LEN,
};
use crate::container::snapshot::Snapshot;
use crate::error;
use crate::format::superblock::{now_unix_ms, Superblock};
use crate::io::{OpenMode, Vfs};
use pgarbor_common::{PgError, Result, SqlState};
use std::path::Path;
use std::sync::Arc;

// ---------------------------------------------------------------------------------------------
// Public reading / inspection helpers
// ---------------------------------------------------------------------------------------------

/// Read and validate only the header, metadata, and superblock of a `.pgbak` file.
pub fn read_backup_manifest(
    vfs: &dyn Vfs,
    path: &Path,
) -> Result<(BackupHeader, BackupManifestMeta, Superblock)> {
    let file = vfs
        .open(path, OpenMode::ReadOnly)
        .map_err(|e| error::open_failed(path, &e))?;
    let total_len = file.len().map_err(|e| error::read_failed(path, &e))?;
    let mut r = SeqReader { file: file.as_ref(), path, pos: 0, total_len };
    let mut hdr_buf = [0u8; STREAM_HEADER_LEN];
    r.read_exact(&mut hdr_buf)?;
    let header = decode_backup_header(&hdr_buf)?;
    let (meta, sb) = read_meta_and_sb::<BackupManifestMeta>(&mut r, path)?;
    let header_mismatch = meta.kind != header.kind
        || meta.page_generation != header.page_generation
        || meta.base_page_count != header.base_page_count
        || meta.target_page_count != header.target_page_count
        || meta.base_commit_seq != header.base_commit_seq;
    let sb_mismatch = (sb.page_size, sb.page_count, sb.commit_seq.0, sb.db_uuid)
        != (header.page_size, header.target_page_count, meta.commit_seq, meta.db_uuid);
    if header_mismatch || sb_mismatch {
        return Err(error::corrupt(format!(
            "backup manifest header/metadata mismatch in \"{}\"",
            path.display()
        )));
    }
    Ok((header, meta, sb))
}

/// Read and validate only the header, metadata, and superblock of a `.pgarc` segment.
pub fn read_archive_manifest(
    vfs: &dyn Vfs,
    path: &Path,
) -> Result<(ArchiveHeader, ArchiveSegmentMeta, Superblock)> {
    let file = vfs
        .open(path, OpenMode::ReadOnly)
        .map_err(|e| error::open_failed(path, &e))?;
    let total_len = file.len().map_err(|e| error::read_failed(path, &e))?;
    let mut r = SeqReader { file: file.as_ref(), path, pos: 0, total_len };
    let mut hdr_buf = [0u8; STREAM_HEADER_LEN];
    r.read_exact(&mut hdr_buf)?;
    let header = decode_archive_header(&hdr_buf)?;
    let (meta, sb) = read_meta_and_sb::<ArchiveSegmentMeta>(&mut r, path)?;
    let header_mismatch = meta.page_generation != header.page_generation
        || meta.from_commit_seq != header.from_commit_seq
        || meta.to_commit_seq != header.to_commit_seq
        || meta.from_page_count != header.from_page_count
        || meta.to_page_count != header.to_page_count;
    let sb_mismatch = (sb.page_size, sb.page_count, sb.commit_seq.0, sb.db_uuid)
        != (header.page_size, header.to_page_count, meta.to_commit_seq, meta.db_uuid);
    if header_mismatch || sb_mismatch {
        return Err(error::corrupt(format!(
            "archive segment header/metadata mismatch in \"{}\"",
            path.display()
        )));
    }
    Ok((header, meta, sb))
}

/// Verify every header, checksum, page, and trailer in a `.pgbak` file.
pub fn verify_backup_file(vfs: &dyn Vfs, path: &Path) -> Result<(BackupManifestMeta, u64)> {
    let file = vfs
        .open(path, OpenMode::ReadOnly)
        .map_err(|e| error::open_failed(path, &e))?;
    let total_len = file.len().map_err(|e| error::read_failed(path, &e))?;
    let mut r = SeqReader { file: file.as_ref(), path, pos: 0, total_len };
    let mut hdr_buf = [0u8; STREAM_HEADER_LEN];
    r.read_exact(&mut hdr_buf)?;
    let header = decode_backup_header(&hdr_buf)?;
    let (meta, sb) = read_meta_and_sb::<BackupManifestMeta>(&mut r, path)?;
    let count = consume_page_records(
        &mut r,
        header.page_size,
        header.base_page_count,
        header.target_page_count,
        sb.commit_seq,
        None,
    )?;
    Ok((meta, count))
}

// ---------------------------------------------------------------------------------------------
// Writing backups & archive segments
// ---------------------------------------------------------------------------------------------

/// Write a full or incremental `.pgbak` backup of `snap` to `dest`.
///
/// When `incremental_from` is `Some(base_path)`:
/// - The source's [`SourceIdentity`] is validated against the base backup's `db_uuid`,
///   `page_generation`, `writer_id`, and `commit_seq`.
/// - If validation fails and `opts.fallback_full` is `false`, returns SQLSTATE `55000`.
/// - If validation fails and `opts.fallback_full` is `true`, writes a full backup instead and
///   sets `BackupReport::fell_back_to_full = true`.
pub fn write_backup(
    vfs: Arc<dyn Vfs>,
    snap: &Snapshot,
    dest: &Path,
    incremental_from: Option<&Path>,
    opts: &BackupOptions,
) -> Result<BackupReport> {
    ensure_backup_unencrypted(is_snapshot_encrypted(snap, vfs.as_ref()))?;
    if snap.pager().deferred_page_count() > 0 {
        return Err(PgError::new(
            SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
            "cannot back up snapshot while unflushed deferred commits exist; call Container::flush_durable() first",
        ));
    }
    let _backup_guard = ActiveBackupGuard::enter("backup", snap);
    let sb = *snap.superblock();
    let src_id = read_source_identity(snap)?;
    let created_unix_ms = opts.created_unix_ms.unwrap_or_else(now_unix_ms);

    let mut kind = BackupKind::Full;
    let mut base_page_count = 0u64;
    let mut base_commit_seq = 0u64;
    let mut base_writer_id: Option<WriterId> = None;
    let mut fell_back_to_full = false;

    if let Some(base_path) = incremental_from {
        let (_base_hdr, base_meta, _base_sb) = read_backup_manifest(vfs.as_ref(), base_path)?;
        let compat = match src_id.as_ref() {
            Some(id) => validate_lineage(
                id,
                base_meta.db_uuid,
                base_meta.page_generation,
                &base_meta.writer_id,
                base_meta.commit_seq,
            ),
            None => Err(diverged_error(
                "source container has no recorded writer identity for incremental backup",
                "Record a writer identity via writable open or run a full backup.",
            )),
        };
        match compat {
            Ok(()) => {
                kind = BackupKind::Incremental;
                base_page_count = base_meta.target_page_count;
                base_commit_seq = base_meta.commit_seq;
                base_writer_id = Some(base_meta.writer_id);
            }
            Err(e) if opts.fallback_full && e.sqlstate == SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE => {
                fell_back_to_full = true;
            }
            Err(e) => return Err(e),
        }
    }

    let (page_generation, writer_id, lineage) = match src_id {
        Some(id) => (id.page_generation, id.writer_id, id.lineage),
        None => (0, WriterId::ZERO, Vec::new()),
    };

    let header = BackupHeader {
        version: BACKUP_FORMAT_VERSION,
        kind,
        base_page_count,
        target_page_count: sb.page_count,
        base_commit_seq,
        page_generation,
        page_size: sb.page_size,
        flags: 0,
    };
    let meta = BackupManifestMeta {
        db_uuid: sb.db_uuid,
        kind,
        writer_id,
        page_generation,
        commit_seq: sb.commit_seq.0,
        commit_lsn: sb.commit_seq.0.saturating_mul(LSN_STEP),
        base_writer_id,
        base_commit_seq,
        base_page_count,
        target_page_count: sb.page_count,
        created_unix_ms,
        lineage,
    };
    let hdr_bytes = encode_backup_header(&header)?;

    let ((pages_written, pages_skipped_free), file_len) =
        atomic_write_file(vfs.as_ref(), dest, opts, |file, tmp_path| {
            let mut w = SeqWriter { file, path: tmp_path, pos: 0 };
            w.write_all(&hdr_bytes)?;
            write_meta_and_sb(&mut w, &meta, &sb)?;
            let counts = write_page_tail(snap, base_page_count, sb.page_count, &mut w)?;
            Ok((counts, w.pos))
        })?;

    Ok(BackupReport {
        path: dest.to_path_buf(),
        kind,
        db_uuid: sb.db_uuid,
        writer_id,
        page_generation,
        base_commit_seq,
        commit_seq: sb.commit_seq.0,
        commit_lsn: meta.commit_lsn,
        base_page_count,
        page_count: sb.page_count,
        pages_written,
        pages_skipped_free,
        file_len,
        created_unix_ms,
        fell_back_to_full,
    })
}

/// Write a `.pgarc` archive segment capturing all non-free pages added after `prev_segment` (or
/// from page 1 when `prev_segment` is `None`). Validates writer lineage and page generation when
/// extending a previous segment.
pub fn write_archive_segment(
    vfs: Arc<dyn Vfs>,
    snap: &Snapshot,
    dest: &Path,
    prev_segment: Option<&Path>,
    segment_no: u64,
    opts: &BackupOptions,
) -> Result<ArchiveReport> {
    ensure_backup_unencrypted(is_snapshot_encrypted(snap, vfs.as_ref()))?;
    if snap.pager().deferred_page_count() > 0 {
        return Err(PgError::new(
            SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
            "cannot archive snapshot while unflushed deferred commits exist; call Container::flush_durable() first",
        ));
    }
    let _backup_guard = ActiveBackupGuard::enter("archive", snap);
    let sb = *snap.superblock();
    let src_id = read_source_identity(snap)?;
    let created_unix_ms = opts.created_unix_ms.unwrap_or_else(now_unix_ms);

    let (from_commit_seq, from_page_count) = if let Some(prev_path) = prev_segment {
        let (_prev_hdr, prev_meta, _prev_sb) = read_archive_manifest(vfs.as_ref(), prev_path)?;
        match src_id.as_ref() {
            Some(id) => validate_lineage(
                id,
                prev_meta.db_uuid,
                prev_meta.page_generation,
                &prev_meta.writer_id,
                prev_meta.to_commit_seq,
            )?,
            None => {
                return Err(diverged_error(
                    "source container has no recorded writer identity for archive extension",
                    "Record a writer identity via writable open before extending an archive chain.",
                ));
            }
        }
        (prev_meta.to_commit_seq, prev_meta.to_page_count)
    } else {
        (0, 0)
    };

    let (page_generation, writer_id, lineage) = match src_id {
        Some(id) => (id.page_generation, id.writer_id, id.lineage),
        None => (0, WriterId::ZERO, Vec::new()),
    };

    let header = ArchiveHeader {
        version: BACKUP_FORMAT_VERSION,
        flags: 0,
        from_commit_seq,
        to_commit_seq: sb.commit_seq.0,
        from_page_count,
        to_page_count: sb.page_count,
        page_generation,
        page_size: sb.page_size,
    };
    let meta = ArchiveSegmentMeta {
        segment_no,
        db_uuid: sb.db_uuid,
        writer_id,
        page_generation,
        from_commit_seq,
        to_commit_seq: sb.commit_seq.0,
        from_page_count,
        to_page_count: sb.page_count,
        commit_lsn: sb.commit_seq.0.saturating_mul(LSN_STEP),
        created_unix_ms,
        lineage,
    };
    let hdr_bytes = encode_archive_header(&header)?;

    let ((pages_written, pages_skipped_free), file_len) =
        atomic_write_file(vfs.as_ref(), dest, opts, |file, tmp_path| {
            let mut w = SeqWriter { file, path: tmp_path, pos: 0 };
            w.write_all(&hdr_bytes)?;
            write_meta_and_sb(&mut w, &meta, &sb)?;
            let counts = write_page_tail(snap, from_page_count, sb.page_count, &mut w)?;
            Ok((counts, w.pos))
        })?;

    Ok(ArchiveReport {
        path: dest.to_path_buf(),
        segment_no,
        db_uuid: sb.db_uuid,
        writer_id,
        page_generation,
        from_commit_seq,
        to_commit_seq: sb.commit_seq.0,
        commit_lsn: meta.commit_lsn,
        from_page_count,
        to_page_count: sb.page_count,
        pages_written,
        pages_skipped_free,
        file_len,
        created_unix_ms,
    })
}
