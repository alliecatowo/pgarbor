//! Restore and integrity verification for content-addressed object stores (`#190`).
use std::fs::{self, File};
use std::io;
use std::path::Path;
use std::sync::atomic::Ordering;

use pgarbor_common::{PageId, PgError, Result, SqlState};
use pgarbor_storage::format::consts::{
    file_len_for, page_offset, slot_offset, FEATURE_ENCRYPTED_PAGES, SUPERBLOCK_SLOT_SIZE,
};
use pgarbor_storage::format::superblock::Superblock;
use pgarbor_storage::io::{parent_dir, sibling_path};

use crate::meta::diverged_err;
use crate::object_store_codec::{hex32, object_key, sha256_bytes, DecodedSegment};

use super::{
    create_temp_file, decode_segment, encrypted_err, read_manifest, remove_stale_wal_sidecars,
    sync_directory, ObjStoreManifest, ObjStoreRestoreReport, ObjStoreVerifyReport, ObjectStore,
    SegmentKind, SegmentMeta, TEMP_COUNTER,
};

/// Restore a `.pga` file at `target_path` from `store` up to `up_to_seq` (or latest if `None`).
/// Refuses to overwrite an existing `target_path`. Streams page-by-page without buffering the DB.
pub fn restore_to<S: ObjectStore>(
    store: &S,
    target_path: &Path,
    up_to_seq: Option<u64>,
) -> Result<ObjStoreRestoreReport> {
    restore_to_with_overwrite(store, target_path, up_to_seq, false)
}

/// Restore a `.pga` file at `target_path` from `store`, optionally allowing overwrite of an existing file.
pub fn restore_to_with_overwrite<S: ObjectStore>(
    store: &S,
    target_path: &Path,
    up_to_seq: Option<u64>,
    overwrite: bool,
) -> Result<ObjStoreRestoreReport> {
    if !overwrite && fs::symlink_metadata(target_path).is_ok() {
        return Err(PgError::new(
            SqlState(*b"58P02"),
            format!("restore target \"{}\" already exists", target_path.display()),
        ));
    }
    let manifest = read_manifest(store)?
        .ok_or_else(|| diverged_err("object store manifest.json not found"))?;
    let chain = select_segment_chain(&manifest, up_to_seq)?;
    let last_meta = *chain.last().ok_or_else(|| PgError::corruption("empty segment chain during restore"))?;
    let final_len = file_len_for(manifest.page_size, last_meta.to_page_count);
    let dir = parent_dir(target_path);
    fs::create_dir_all(&dir).map_err(|e| PgError::io(&format!("create dir \"{}\"", dir.display()), &e))?;
    let tmp = sibling_path(
        target_path,
        &format!(".objrestore-tmp-{}-{}", std::process::id(), TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)),
    );
    let stream_res = (|| -> Result<(Superblock, u64)> {
        let f = create_temp_file(&tmp)
            .map_err(|e| PgError::io(&format!("create restore temp \"{}\"", tmp.display()), &e))?;
        f.set_len(final_len)
            .map_err(|e| PgError::io(&format!("size restore temp \"{}\"", tmp.display()), &e))?;
        write_all_at(&f, slot_offset(1), &[0u8; SUPERBLOCK_SLOT_SIZE])
            .map_err(|e| PgError::io(&format!("init restore temp \"{}\"", tmp.display()), &e))?;
        let (mut prev, mut final_sb, mut pages_restored) = (None, None, 0u64);
        for meta in &chain {
            validate_chain_step(prev, meta, manifest.page_generation)?;
            let seg = fetch_and_verify_segment(store, meta, &manifest)?;
            if (seg.superblock.feature_flags & FEATURE_ENCRYPTED_PAGES) != 0 {
                return Err(encrypted_err());
            }
            for (page_id, digest) in &seg.entries {
                let bytes = read_and_verify_object(store, *page_id, digest, manifest.page_size)?;
                write_all_at(&f, page_offset(manifest.page_size, PageId(*page_id)), &bytes)
                    .map_err(|e| PgError::io(&format!("write restore page {page_id}"), &e))?;
                pages_restored += 1;
            }
            final_sb = Some(seg.superblock);
            prev = Some(*meta);
        }
        let sb = final_sb.ok_or_else(|| PgError::corruption("empty segment chain during restore"))?;
        let sb_slot = sb.encode()?;
        write_all_at(&f, slot_offset(0), &sb_slot)
            .map_err(|e| PgError::io("write restore superblock", &e))?;
        f.sync_all().map_err(|e| PgError::io("sync restore temp", &e))?;
        drop(f);
        if overwrite {
            if remove_stale_wal_sidecars(target_path)? {
                sync_directory(&dir).map_err(|e| PgError::io(&format!("sync dir \"{}\"", dir.display()), &e))?;
            }
            fs::rename(&tmp, target_path)
                .map_err(|e| PgError::io(&format!("restore to \"{}\"", target_path.display()), &e))?;
        } else {
            fs::hard_link(&tmp, target_path).map_err(|e| {
                if e.kind() == io::ErrorKind::AlreadyExists {
                    PgError::new(SqlState(*b"58P02"), format!("restore target \"{}\" already exists", target_path.display()))
                } else {
                    PgError::io(&format!("restore to \"{}\"", target_path.display()), &e)
                }
            })?;
            let _ = fs::remove_file(&tmp);
        }
        let _ = remove_stale_wal_sidecars(target_path)?;
        sync_directory(&dir).map_err(|e| PgError::io(&format!("sync dir \"{}\"", dir.display()), &e))?;
        Ok((sb, pages_restored))
    })();
    let (sb, pages_restored) = match stream_res {
        Ok(v) => v,
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
    };
    Ok(ObjStoreRestoreReport {
        path: target_path.to_path_buf(),
        db_uuid: sb.db_uuid.0,
        commit_seq: sb.commit_seq.0,
        page_count: sb.page_count,
        page_size: sb.page_size,
        page_generation: manifest.page_generation,
        segments_applied: chain.len(),
        pages_restored,
        bytes_written: final_len,
    })
}

/// Verify every segment and every referenced page object digest recorded in `manifest.json`.
pub fn verify_store<S: ObjectStore>(store: &S) -> Result<ObjStoreVerifyReport> {
    let manifest = read_manifest(store)?
        .ok_or_else(|| diverged_err("object store manifest.json not found"))?;
    let last = manifest.segments.last()
        .ok_or_else(|| PgError::corruption("object store manifest has no segments"))?;
    if manifest.latest_commit_seq != last.commit_seq {
        return Err(PgError::corruption(format!(
            "manifest latest_commit_seq {} disagrees with last segment {}",
            manifest.latest_commit_seq, last.commit_seq
        )));
    }
    let (mut objects_verified, mut prev, mut prev_any_seq) = (0u64, None::<&SegmentMeta>, None::<u64>);
    for meta in &manifest.segments {
        if meta.kind == SegmentKind::Base {
            if prev_any_seq.is_some_and(|p| meta.commit_seq <= p) {
                return Err(PgError::corruption(format!("base segment \"{}\" commit_seq is not monotonic", meta.key)));
            }
            prev = None;
        }
        validate_chain_step(prev, meta, manifest.page_generation)?;
        let seg = fetch_and_verify_segment(store, meta, &manifest)?;
        for (page_id, digest) in &seg.entries {
            let _ = read_and_verify_object(store, *page_id, digest, manifest.page_size)?;
            objects_verified += 1;
        }
        prev = Some(meta);
        prev_any_seq = Some(meta.commit_seq);
    }
    Ok(ObjStoreVerifyReport {
        segments_verified: manifest.segments.len(),
        objects_verified,
        latest_commit_seq: manifest.latest_commit_seq,
    })
}

fn read_and_verify_object<S: ObjectStore>(
    store: &S,
    page_id: u64,
    expected: &[u8; 32],
    page_size: u32,
) -> Result<Vec<u8>> {
    let key = object_key(expected);
    let obj = store
        .get(&key)?
        .ok_or_else(|| PgError::corruption(format!("missing page object \"{key}\" for page {page_id}")))?;
    let actual = sha256_bytes(&obj);
    if actual != *expected {
        return Err(PgError::corruption(format!(
            "SHA-256 mismatch for \"{key}\": expected {}, got {}",
            hex32(expected),
            hex32(&actual)
        )));
    }
    if obj.len() != page_size as usize {
        return Err(PgError::corruption(format!("object \"{key}\" len {}, expected {page_size}", obj.len())));
    }
    Ok(obj)
}

fn select_segment_chain(
    manifest: &ObjStoreManifest,
    up_to_seq: Option<u64>,
) -> Result<Vec<&SegmentMeta>> {
    let target = up_to_seq.unwrap_or(manifest.latest_commit_seq);
    let base_idx = manifest
        .segments
        .iter()
        .rposition(|s| s.kind == SegmentKind::Base && s.commit_seq <= target)
        .ok_or_else(|| diverged_err(format!("no base snapshot at or before commit {target}")))?;
    let mut chain = vec![&manifest.segments[base_idx]];
    for seg in &manifest.segments[base_idx + 1..] {
        if seg.commit_seq > target || seg.kind == SegmentKind::Base {
            break;
        }
        chain.push(seg);
    }
    Ok(chain)
}

fn validate_chain_step(prev: Option<&SegmentMeta>, cur: &SegmentMeta, page_generation: u64) -> Result<()> {
    if cur.page_generation != page_generation {
        return Err(PgError::corruption(format!("segment \"{}\" generation mismatch", cur.key)));
    }
    match prev {
        None if cur.kind != SegmentKind::Base => Err(PgError::corruption("expected base segment")),
        Some(_) if cur.kind != SegmentKind::Incremental => Err(PgError::corruption("expected incremental segment")),
        Some(p) if cur.base_commit_seq != p.commit_seq => {
            Err(PgError::corruption(format!("segment \"{}\" commit chain broken", cur.key)))
        }
        Some(p) if cur.commit_seq <= p.commit_seq => {
            Err(PgError::corruption(format!("segment \"{}\" commit chain broken", cur.key)))
        }
        Some(p) if cur.from_page_count != p.to_page_count => {
            Err(PgError::corruption(format!("segment \"{}\" page range broken", cur.key)))
        }
        Some(_) if cur.to_page_count < cur.from_page_count => {
            Err(PgError::corruption(format!("segment \"{}\" page range broken", cur.key)))
        }
        _ => Ok(()),
    }
}

fn fetch_and_verify_segment<S: ObjectStore>(
    store: &S,
    meta: &SegmentMeta,
    manifest: &ObjStoreManifest,
) -> Result<DecodedSegment> {
    let bytes = store
        .get(&meta.key)?
        .ok_or_else(|| PgError::corruption(format!("missing segment \"{}\"", meta.key)))?;
    let actual_hex = hex32(&sha256_bytes(&bytes));
    if actual_hex != meta.sha256 {
        return Err(PgError::corruption(format!(
            "segment \"{}\" SHA-256 mismatch: expected {}, got {actual_hex}",
            meta.key, meta.sha256
        )));
    }
    decode_segment(&bytes, meta, manifest)
}

#[cfg(unix)]
fn write_all_at(file: &File, mut offset: u64, mut buf: &[u8]) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    while !buf.is_empty() {
        match file.write_at(buf, offset) {
            Ok(0) => return Err(io::Error::new(io::ErrorKind::WriteZero, "short write")),
            Ok(n) => {
                offset += n as u64;
                buf = &buf[n..];
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(not(unix))]
fn write_all_at(mut file: &File, offset: u64, buf: &[u8]) -> io::Result<()> {
    use std::io::{Seek, SeekFrom, Write};
    file.seek(SeekFrom::Start(offset))?;
    file.write_all(buf)
}
