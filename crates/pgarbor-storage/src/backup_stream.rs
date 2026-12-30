//! Low-level stream header, metadata, superblock, and page-tail framing codecs.

use super::{
    ArchiveHeader, BackupHeader, BackupKind, BackupOptions, ARCHIVE_MAGIC, BACKUP_FORMAT_VERSION,
    BACKUP_MAGIC, BACKUP_TEMP_SUFFIX, STREAM_HEADER_LEN,
};
use crate::container::options::SyncMode;
use crate::container::recovery::read_slots;
use crate::container::snapshot::Snapshot;
use crate::error;
use crate::format::consts::{
    is_valid_page_size, page_offset, PageKind, FEATURE_ENCRYPTED_PAGES, SUPERBLOCK_SLOT_SIZE,
};
use crate::format::page::decode_page;
use crate::format::superblock::{SlotStatus, Superblock};
use crate::io::{parent_dir, sibling_path, FileIo, OpenMode, Vfs};
use pgarbor_common::{CommitSeq, PageId, PgError, Result, SqlState};
use serde::{Deserialize, Serialize};
use std::path::Path;

/// Maximum metadata JSON length accepted when reading a stream (16 MiB).
const MAX_META_LEN: usize = 16 << 20;
/// Record tags inside the page stream section.
const RECORD_TAG_END: u8 = 0;
const RECORD_TAG_PAGE: u8 = 1;

fn put_u32(buf: &mut [u8], off: usize, v: u32) {
    buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

fn put_u64(buf: &mut [u8], off: usize, v: u64) {
    buf[off..off + 8].copy_from_slice(&v.to_le_bytes());
}

fn get_bytes<const N: usize>(buf: &[u8], off: usize) -> Result<[u8; N]> {
    buf.get(off..off + N)
        .and_then(|s| <[u8; N]>::try_from(s).ok())
        .ok_or_else(|| error::corrupt(format!("truncated stream header at offset {off}")))
}

fn get_u32(buf: &[u8], off: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(get_bytes::<4>(buf, off)?))
}

fn get_u64(buf: &[u8], off: usize) -> Result<u64> {
    Ok(u64::from_le_bytes(get_bytes::<8>(buf, off)?))
}

pub(super) fn encode_backup_header(h: &BackupHeader) -> Result<[u8; STREAM_HEADER_LEN]> {
    if !is_valid_page_size(h.page_size) {
        return Err(PgError::internal(format!("invalid page size {}", h.page_size)));
    }
    let mut b = [0u8; STREAM_HEADER_LEN];
    b[0..8].copy_from_slice(&BACKUP_MAGIC);
    put_u32(&mut b, 8, h.version);
    put_u32(&mut b, 12, h.kind as u32);
    put_u64(&mut b, 16, h.base_page_count);
    put_u64(&mut b, 24, h.target_page_count);
    put_u64(&mut b, 32, h.base_commit_seq);
    put_u64(&mut b, 40, h.page_generation);
    put_u32(&mut b, 48, h.page_size);
    put_u32(&mut b, 52, h.flags);
    // 56..60 reserved = 0
    let crc = crc32c::crc32c(&b[0..60]);
    put_u32(&mut b, 60, crc);
    Ok(b)
}

pub(super) fn decode_backup_header(b: &[u8]) -> Result<BackupHeader> {
    if b.len() < STREAM_HEADER_LEN {
        return Err(error::corrupt("backup file is truncated before header end"));
    }
    if get_bytes::<8>(b, 0)? != BACKUP_MAGIC {
        return Err(error::corrupt("file is not a PGArbor backup (.pgbak)"));
    }
    let stored = get_u32(b, 60)?;
    let calc = crc32c::crc32c(&b[0..60]);
    if stored != calc {
        return Err(error::corrupt(format!(
            "backup header checksum failed: calculated {calc} but expected {stored}"
        )));
    }
    let version = get_u32(b, 8)?;
    if version != BACKUP_FORMAT_VERSION {
        return Err(error::corrupt(format!("unsupported backup format version {version}")));
    }
    let kind_raw = get_u32(b, 12)?;
    let kind = BackupKind::from_u32(kind_raw)
        .ok_or_else(|| error::corrupt(format!("unknown backup kind {kind_raw}")))?;
    let base_page_count = get_u64(b, 16)?;
    let target_page_count = get_u64(b, 24)?;
    let base_commit_seq = get_u64(b, 32)?;
    let page_generation = get_u64(b, 40)?;
    let page_size = get_u32(b, 48)?;
    let flags = get_u32(b, 52)?;
    let reserved = get_u32(b, 56)?;
    if flags != 0 || reserved != 0 {
        return Err(error::corrupt("unsupported backup header flags"));
    }
    if !is_valid_page_size(page_size) {
        return Err(error::corrupt(format!("invalid page size {page_size} in backup header")));
    }
    if target_page_count < base_page_count {
        return Err(error::corrupt("backup target page count is smaller than base page count"));
    }
    Ok(BackupHeader {
        version,
        kind,
        base_page_count,
        target_page_count,
        base_commit_seq,
        page_generation,
        page_size,
        flags,
    })
}

pub(super) fn encode_archive_header(h: &ArchiveHeader) -> Result<[u8; STREAM_HEADER_LEN]> {
    if !is_valid_page_size(h.page_size) {
        return Err(PgError::internal(format!("invalid page size {}", h.page_size)));
    }
    let mut b = [0u8; STREAM_HEADER_LEN];
    b[0..8].copy_from_slice(&ARCHIVE_MAGIC);
    put_u32(&mut b, 8, h.version);
    put_u32(&mut b, 12, h.flags);
    put_u64(&mut b, 16, h.from_commit_seq);
    put_u64(&mut b, 24, h.to_commit_seq);
    put_u64(&mut b, 32, h.from_page_count);
    put_u64(&mut b, 40, h.to_page_count);
    put_u64(&mut b, 48, h.page_generation);
    put_u32(&mut b, 56, h.page_size);
    let crc = crc32c::crc32c(&b[0..60]);
    put_u32(&mut b, 60, crc);
    Ok(b)
}

pub(super) fn decode_archive_header(b: &[u8]) -> Result<ArchiveHeader> {
    if b.len() < STREAM_HEADER_LEN {
        return Err(error::corrupt("archive segment is truncated before header end"));
    }
    if get_bytes::<8>(b, 0)? != ARCHIVE_MAGIC {
        return Err(error::corrupt("file is not a PGArbor archive segment (.pgarc)"));
    }
    let stored = get_u32(b, 60)?;
    let calc = crc32c::crc32c(&b[0..60]);
    if stored != calc {
        return Err(error::corrupt(format!(
            "archive header checksum failed: calculated {calc} but expected {stored}"
        )));
    }
    let version = get_u32(b, 8)?;
    if version != BACKUP_FORMAT_VERSION {
        return Err(error::corrupt(format!("unsupported archive format version {version}")));
    }
    let flags = get_u32(b, 12)?;
    if flags != 0 {
        return Err(error::corrupt("unsupported archive header flags"));
    }
    let from_commit_seq = get_u64(b, 16)?;
    let to_commit_seq = get_u64(b, 24)?;
    let from_page_count = get_u64(b, 32)?;
    let to_page_count = get_u64(b, 40)?;
    let page_generation = get_u64(b, 48)?;
    let page_size = get_u32(b, 56)?;
    if !is_valid_page_size(page_size) {
        return Err(error::corrupt(format!("invalid page size {page_size} in archive header")));
    }
    if to_commit_seq < from_commit_seq {
        return Err(error::corrupt("archive segment commit range is reversed"));
    }
    if to_page_count < from_page_count {
        return Err(error::corrupt("archive segment page range is reversed"));
    }
    Ok(ArchiveHeader {
        version,
        flags,
        from_commit_seq,
        to_commit_seq,
        from_page_count,
        to_page_count,
        page_generation,
        page_size,
    })
}

/// Sequential writer over a `FileIo`.
pub(super) struct SeqWriter<'a> {
    pub(super) file: &'a dyn FileIo,
    pub(super) path: &'a Path,
    pub(super) pos: u64,
}

impl<'a> SeqWriter<'a> {
    pub(super) fn write_all(&mut self, bytes: &[u8]) -> Result<()> {
        self.file
            .write_all_at(self.pos, bytes)
            .map_err(|e| error::write_failed(self.path, &e))?;
        self.pos += bytes.len() as u64;
        Ok(())
    }
}

/// Sequential reader over a `FileIo`.
pub(super) struct SeqReader<'a> {
    pub(super) file: &'a dyn FileIo,
    pub(super) path: &'a Path,
    pub(super) pos: u64,
    pub(super) total_len: u64,
}

impl<'a> SeqReader<'a> {
    pub(super) fn read_exact(&mut self, buf: &mut [u8]) -> Result<()> {
        let end = self
            .pos
            .checked_add(buf.len() as u64)
            .ok_or_else(|| error::corrupt("stream read offset overflow"))?;
        if end > self.total_len {
            return Err(error::corrupt(format!(
                "stream file \"{}\" is truncated at offset {}",
                self.path.display(),
                self.pos
            )));
        }
        self.file
            .read_exact_at(self.pos, buf)
            .map_err(|e| error::read_failed(self.path, &e))?;
        self.pos = end;
        Ok(())
    }
}

pub(super) fn write_meta_and_sb<T: Serialize>(
    w: &mut SeqWriter<'_>,
    meta: &T,
    sb: &Superblock,
) -> Result<()> {
    let meta_json = serde_json::to_vec(meta)
        .map_err(|e| PgError::internal(format!("failed to encode stream metadata: {e}")))?;
    if meta_json.len() > MAX_META_LEN {
        return Err(PgError::internal("stream metadata exceeds maximum size"));
    }
    let meta_len = meta_json.len() as u32;
    let meta_crc = crc32c::crc32c(&meta_json);
    w.write_all(&meta_len.to_le_bytes())?;
    w.write_all(&meta_json)?;
    w.write_all(&meta_crc.to_le_bytes())?;

    let sb_bytes = sb.encode()?;
    let sb_crc = crc32c::crc32c(&sb_bytes);
    w.write_all(&sb_bytes)?;
    w.write_all(&sb_crc.to_le_bytes())?;
    Ok(())
}

pub(super) fn read_meta_and_sb<T: for<'de> Deserialize<'de>>(
    r: &mut SeqReader<'_>,
    path: &Path,
) -> Result<(T, Superblock)> {
    let mut len_buf = [0u8; 4];
    r.read_exact(&mut len_buf)?;
    let meta_len = u32::from_le_bytes(len_buf) as usize;
    if meta_len > MAX_META_LEN {
        return Err(error::corrupt(format!("stream metadata length {meta_len} exceeds limit")));
    }
    let mut meta_bytes = vec![0u8; meta_len];
    r.read_exact(&mut meta_bytes)?;
    let mut crc_buf = [0u8; 4];
    r.read_exact(&mut crc_buf)?;
    let stored_meta_crc = u32::from_le_bytes(crc_buf);
    let calc_meta_crc = crc32c::crc32c(&meta_bytes);
    if stored_meta_crc != calc_meta_crc {
        return Err(error::corrupt(format!(
            "stream metadata checksum failed: calculated {calc_meta_crc} but expected {stored_meta_crc}"
        )));
    }
    let meta: T = serde_json::from_slice(&meta_bytes)
        .map_err(|e| error::corrupt(format!("malformed stream metadata: {e}")))?;

    let mut sb_bytes = vec![0u8; SUPERBLOCK_SLOT_SIZE];
    r.read_exact(&mut sb_bytes)?;
    r.read_exact(&mut crc_buf)?;
    let stored_sb_crc = u32::from_le_bytes(crc_buf);
    let calc_sb_crc = crc32c::crc32c(&sb_bytes);
    if stored_sb_crc != calc_sb_crc {
        return Err(error::corrupt(format!(
            "stream superblock checksum failed: calculated {calc_sb_crc} but expected {stored_sb_crc}"
        )));
    }
    let sb = match Superblock::decode(&sb_bytes)? {
        SlotStatus::Valid(s) => s,
        other => {
            return Err(error::corrupt(format!(
                "invalid superblock in stream \"{}\": {}",
                path.display(),
                other.describe()
            )));
        }
    };
    Ok((meta, sb))
}

pub(super) fn is_snapshot_encrypted(snap: &Snapshot, vfs: &dyn Vfs) -> bool {
    if vfs.is_encrypted() || (snap.superblock().feature_flags & FEATURE_ENCRYPTED_PAGES) != 0 {
        return true;
    }
    read_slots(snap.pager().file(), snap.pager().path())
        .map(|slots| {
            slots
                .iter()
                .any(|s| s.valid().is_some_and(|sb| (sb.feature_flags & FEATURE_ENCRYPTED_PAGES) != 0))
        })
        .unwrap_or(false)
}

pub(super) fn ensure_backup_unencrypted(encrypted: bool) -> Result<()> {
    if encrypted {
        Err(PgError::unimplemented(
            "BACKUP-ENC",
            "backup, archive, and restore are unsupported on encrypted databases",
        ))
    } else {
        Ok(())
    }
}

/// Write every non-free page in `(from_exclusive + 1)..=to_inclusive` from `snap` into `w`.
/// Returns `(pages_written, pages_skipped_free)`.
pub(super) fn write_page_tail(
    snap: &Snapshot,
    from_exclusive: u64,
    to_inclusive: u64,
    w: &mut SeqWriter<'_>,
) -> Result<(u64, u64)> {
    if snap.pager().deferred_page_count() > 0 {
        return Err(PgError::new(
            SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
            "cannot back up snapshot while unflushed deferred commits exist; call Container::flush_durable() first",
        ));
    }
    let ps = snap.superblock().page_size;
    let file = snap.pager().file();
    let max_commit = snap.commit_seq();
    let mut raw = vec![0u8; ps as usize];
    let mut hdr_buf = [0u8; 9];
    let mut written = 0u64;
    let mut skipped = 0u64;
    let mut running_crc = 0u32;

    for id_num in from_exclusive.saturating_add(1)..=to_inclusive {
        let id = PageId(id_num);
        if let Err(e) = file.read_exact_at(page_offset(ps, id), &mut raw) {
            return Err(if e.kind() == std::io::ErrorKind::UnexpectedEof {
                error::invalid_page(id, "page lies beyond end of file during backup")
            } else {
                error::read_failed(snap.pager().path(), &e)
            });
        }
        if raw.iter().all(|&b| b == 0) {
            skipped += 1;
            continue;
        }
        let decoded = decode_page(ps, id, &raw)?;
        if decoded.kind == PageKind::FreeList {
            skipped += 1;
            continue;
        }
        if decoded.commit_seq > max_commit {
            return Err(error::invalid_page(
                id,
                format!(
                    "page written by commit {}, newer than backup snapshot commit {}",
                    decoded.commit_seq.0, max_commit.0
                ),
            ));
        }
        let id_bytes = id_num.to_le_bytes();
        let rec_crc = crc32c::crc32c_append(crc32c::crc32c(&id_bytes), &raw);
        hdr_buf[0] = RECORD_TAG_PAGE;
        hdr_buf[1..9].copy_from_slice(&id_bytes);
        w.write_all(&hdr_buf)?;
        w.write_all(&raw)?;
        w.write_all(&rec_crc.to_le_bytes())?;
        running_crc = crc32c::crc32c_append(running_crc, &rec_crc.to_le_bytes());
        written += 1;
    }

    let mut trailer = [0u8; 13];
    trailer[0] = RECORD_TAG_END;
    let count_bytes = written.to_le_bytes();
    trailer[1..9].copy_from_slice(&count_bytes);
    let end_crc = crc32c::crc32c_append(running_crc, &count_bytes);
    trailer[9..13].copy_from_slice(&end_crc.to_le_bytes());
    w.write_all(&trailer)?;
    Ok((written, skipped))
}

/// Read, verify, and apply every page record in `r` into `dest` (if `Some`), checking page ids lie
/// within `(from_exclusive + 1)..=to_inclusive`. Returns the number of page records verified.
pub(super) fn consume_page_records(
    r: &mut SeqReader<'_>,
    ps: u32,
    from_exclusive: u64,
    to_inclusive: u64,
    max_commit: CommitSeq,
    dest: Option<(&dyn FileIo, &Path)>,
) -> Result<u64> {
    let mut tag = [0u8; 1];
    let mut id_buf = [0u8; 8];
    let mut crc_buf = [0u8; 4];
    let mut raw = vec![0u8; ps as usize];
    let mut count = 0u64;
    let mut running_crc = 0u32;

    loop {
        r.read_exact(&mut tag)?;
        match tag[0] {
            RECORD_TAG_PAGE => {
                r.read_exact(&mut id_buf)?;
                let id_num = u64::from_le_bytes(id_buf);
                if id_num <= from_exclusive || id_num > to_inclusive {
                    return Err(error::corrupt(format!(
                        "stream page id {id_num} outside declared range ({from_exclusive}, {to_inclusive}]"
                    )));
                }
                r.read_exact(&mut raw)?;
                r.read_exact(&mut crc_buf)?;
                let stored_crc = u32::from_le_bytes(crc_buf);
                let calc_crc = crc32c::crc32c_append(crc32c::crc32c(&id_buf), &raw);
                if stored_crc != calc_crc {
                    return Err(error::corrupt(format!(
                        "stream checksum failed for page {id_num}: calculated {calc_crc} but expected {stored_crc}"
                    )));
                }
                let decoded = decode_page(ps, PageId(id_num), &raw)?;
                if decoded.commit_seq > max_commit {
                    return Err(error::corrupt(format!(
                        "stream page {id_num} has commit sequence {} newer than superblock commit {}",
                        decoded.commit_seq.0, max_commit.0
                    )));
                }
                if let Some((out_file, out_path)) = dest {
                    out_file
                        .write_all_at(page_offset(ps, PageId(id_num)), &raw)
                        .map_err(|e| error::write_failed(out_path, &e))?;
                }
                running_crc = crc32c::crc32c_append(running_crc, &calc_crc.to_le_bytes());
                count += 1;
            }
            RECORD_TAG_END => {
                let mut count_buf = [0u8; 8];
                r.read_exact(&mut count_buf)?;
                let expected_count = u64::from_le_bytes(count_buf);
                r.read_exact(&mut crc_buf)?;
                let stored_end_crc = u32::from_le_bytes(crc_buf);
                let calc_end_crc = crc32c::crc32c_append(running_crc, &count_buf);
                if expected_count != count {
                    return Err(error::corrupt(format!(
                        "stream page count mismatch: header says {expected_count} but saw {count}"
                    )));
                }
                if stored_end_crc != calc_end_crc {
                    return Err(error::corrupt("stream trailer checksum mismatch"));
                }
                if r.pos != r.total_len {
                    return Err(error::corrupt("unexpected trailing bytes after end of stream"));
                }
                return Ok(count);
            }
            other => {
                return Err(error::corrupt(format!("unknown stream record tag {other}")));
            }
        }
    }
}

/// Atomically create a new temp file alongside `dest`, call `write_fn`, sync, and rename.
pub(super) fn atomic_write_file<T>(
    vfs: &dyn Vfs,
    dest: &Path,
    opts: &BackupOptions,
    write_fn: impl FnOnce(&dyn FileIo, &Path) -> Result<(T, u64)>,
) -> Result<(T, u64)> {
    if !opts.overwrite && vfs.exists(dest).map_err(|e| error::open_failed(dest, &e))? {
        return Err(error::open_failed(
            dest,
            &std::io::Error::from(std::io::ErrorKind::AlreadyExists),
        ));
    }
    let tmp = sibling_path(dest, BACKUP_TEMP_SUFFIX);
    let file = vfs
        .open(&tmp, OpenMode::CreateNew)
        .map_err(|e| error::open_failed(&tmp, &e))?;
    let outcome = write_fn(file.as_ref(), &tmp).and_then(|res| {
        if opts.sync == SyncMode::Full {
            file.sync_all().map_err(|e| error::fsync_failed(&tmp, &e))?;
        }
        Ok(res)
    });
    let (value, len) = match outcome {
        Ok(v) => v,
        Err(e) => {
            drop(file);
            let _ = vfs.remove_file(&tmp);
            return Err(e);
        }
    };
    let pub_res = if opts.overwrite {
        vfs.rename(&tmp, dest)
    } else {
        vfs.rename_noreplace(&tmp, dest)
    };
    if let Err(e) = pub_res {
        drop(file);
        let _ = vfs.remove_file(&tmp);
        return Err(if e.kind() == std::io::ErrorKind::AlreadyExists {
            error::open_failed(dest, &e)
        } else {
            error::rename_failed(&tmp, dest, &e)
        });
    }
    if opts.sync == SyncMode::Full {
        let dir = parent_dir(dest);
        vfs.sync_dir(&dir).map_err(|e| error::fsync_failed(&dir, &e))?;
    }
    drop(file);
    Ok((value, len))
}
