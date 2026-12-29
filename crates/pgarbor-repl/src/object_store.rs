//! Content-addressed immutable CoW page streaming to an object store (`#190`).
//!
//! Layout under an [`ObjectStore`] root:
//! - `manifest.json`: atomically replaced index of base snapshots and incremental segments.
//! - `objects/sha256/<2-hex>/<64-hex>`: immutable deduplicated raw page blobs.
//! - `segments/<20-digit-commit_seq>-<64-hex>.seg`: immutable binary segment recording the
//!   superblock slot and `(page_id, sha256)` page table for one sync step, sealed with SHA-256.
//!
//! Encrypted containers fail closed with SQLSTATE `0A000` (`REPL-OBJSTORE-ENC`).
//! Zero external JSON dependencies: manifest codec uses pure stdlib.
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use pgarbor::Database;
use pgarbor_common::{PageId, PgError, Result, SqlState};
use pgarbor_storage::container::recovery::read_slots;
use pgarbor_storage::container::snapshot::Snapshot;
use pgarbor_storage::format::consts::{
    file_len_for, page_offset, slot_offset, PageKind, FEATURE_ENCRYPTED_PAGES, SUPERBLOCK_SLOT_SIZE,
};
use pgarbor_storage::format::page::decode_page;
use pgarbor_storage::format::superblock::Superblock;
use pgarbor_storage::io::{parent_dir, sibling_path};
use pgarbor_storage::wal::{wal_path_for, wal_tmp_path_for};

use crate::meta::{diverged_err, read_identity_from_kv};
use crate::object_store_codec::{
    decode_manifest_json, decode_segment, encode_manifest_json, encode_segment, hex32, object_key,
    sha256_bytes, validate_key, DecodedSegment, SegmentHeader, MAX_MANIFEST_BYTES,
};
pub use crate::object_store_codec::{SEGMENT_MAGIC, SEGMENT_VERSION};

/// Manifest filename stored at the root of an object store.
pub const MANIFEST_KEY: &str = "manifest.json";
/// Current manifest format version.
pub const MANIFEST_VERSION: u32 = 1;
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Abstract immutable object-store backend (filesystem, S3, R2, GCS, or in-memory test double).
pub trait ObjectStore: Send + Sync + std::fmt::Debug {
    /// Store immutable bytes under `key`. Implementations may treat an existing object as a no-op.
    fn put(&self, key: &str, data: &[u8]) -> Result<()>;
    /// Read raw bytes at `key`, returning `Ok(None)` when absent.
    fn get(&self, key: &str) -> Result<Option<Vec<u8>>>;
    /// Check whether `key` exists without downloading its payload.
    fn exists(&self, key: &str) -> Result<bool>;
    /// Atomically replace a mutable object (such as `manifest.json`).
    fn put_atomic(&self, key: &str, data: &[u8]) -> Result<()>;
}

/// Filesystem-backed [`ObjectStore`] using durable temp-file + fsync + rename writes.
#[derive(Clone, Debug)]
pub struct LocalObjectStore {
    root: PathBuf,
}

impl LocalObjectStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }
    pub fn root(&self) -> &Path {
        &self.root
    }
    fn resolve(&self, key: &str) -> Result<PathBuf> {
        validate_key(key)?;
        check_not_symlink(&self.root)?;
        let mut cur = self.root.clone();
        for part in key.split('/') {
            cur.push(part);
            check_not_symlink(&cur)?;
        }
        Ok(cur)
    }
    fn write_atomic_file(&self, dest: &Path, data: &[u8]) -> Result<()> {
        let dir = parent_dir(dest);
        fs::create_dir_all(&dir).map_err(|e| PgError::io(&format!("create dir \"{}\"", dir.display()), &e))?;
        let tmp = sibling_path(
            dest,
            &format!(".tmp-{}-{}", std::process::id(), TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)),
        );
        let res = (|| -> io::Result<()> {
            let mut f = create_temp_file(&tmp)?;
            f.write_all(data)?;
            f.sync_all()?;
            drop(f);
            fs::rename(&tmp, dest)?;
            sync_directory(&dir)
        })();
        if let Err(e) = res {
            let _ = fs::remove_file(&tmp);
            return Err(PgError::io(&format!("write object \"{}\"", dest.display()), &e));
        }
        Ok(())
    }
}

impl ObjectStore for LocalObjectStore {
    fn put(&self, key: &str, data: &[u8]) -> Result<()> {
        let dest = self.resolve(key)?;
        if dest.exists() {
            return Ok(());
        }
        self.write_atomic_file(&dest, data)
    }
    fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        let path = self.resolve(key)?;
        match fs::read(&path) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(PgError::io(&format!("read object \"{}\"", path.display()), &e)),
        }
    }
    fn exists(&self, key: &str) -> Result<bool> {
        let path = self.resolve(key)?;
        path.try_exists().map_err(|e| PgError::io(&format!("stat object \"{}\"", path.display()), &e))
    }
    fn put_atomic(&self, key: &str, data: &[u8]) -> Result<()> {
        let dest = self.resolve(key)?;
        self.write_atomic_file(&dest, data)
    }
}

/// Whether a segment carries a full base snapshot or only pages appended after the prior segment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SegmentKind {
    Base = 1,
    Incremental = 2,
}

impl SegmentKind {
    pub(crate) fn as_str(self) -> &'static str { if self == SegmentKind::Base { "base" } else { "incremental" } }
    pub(crate) fn from_str(s: &str) -> Option<Self> { match s { "base" => Some(Self::Base), "incremental" => Some(Self::Incremental), _ => None } }
    pub(crate) fn from_u8(b: u8) -> Option<Self> { match b { 1 => Some(Self::Base), 2 => Some(Self::Incremental), _ => None } }
}

/// Manifest descriptor for one immutable `.seg` segment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SegmentMeta {
    pub commit_seq: u64,
    pub base_commit_seq: u64,
    pub kind: SegmentKind,
    pub from_page_count: u64,
    pub to_page_count: u64,
    pub page_generation: u64,
    pub page_count_stored: u64,
    pub key: String,
    pub sha256: String,
}

/// Root manifest stored at `manifest.json`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObjStoreManifest {
    pub version: u32,
    pub db_uuid: [u8; 16],
    pub page_size: u32,
    pub page_generation: u64,
    pub latest_commit_seq: u64,
    pub segments: Vec<SegmentMeta>,
}

/// Summary of one [`sync_snapshot`] / [`sync_database`] pass.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObjStoreSyncReport {
    pub committed: bool,
    pub kind: Option<SegmentKind>,
    pub commit_seq: u64,
    pub page_count: u64,
    pub page_generation: u64,
    pub pages_uploaded: u64,
    pub pages_deduplicated: u64,
    pub pages_skipped: u64,
    pub bytes_uploaded: u64,
    pub segment_key: Option<String>,
    pub segment_sha256: Option<String>,
}

/// Summary of one [`restore_to`] operation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObjStoreRestoreReport {
    pub path: PathBuf,
    pub db_uuid: [u8; 16],
    pub commit_seq: u64,
    pub page_count: u64,
    pub page_size: u32,
    pub page_generation: u64,
    pub segments_applied: usize,
    pub pages_restored: u64,
    pub bytes_written: u64,
}

/// Summary of one [`verify_store`] integrity sweep.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObjStoreVerifyReport {
    pub segments_verified: usize,
    pub objects_verified: u64,
    pub latest_commit_seq: u64,
}

pub(crate) fn encrypted_err() -> PgError {
    PgError::unimplemented(
        "REPL-OBJSTORE-ENC",
        "streaming encrypted containers to an object store is not yet supported",
    )
}

/// Read and parse `manifest.json` from `store` (`Ok(None)` if empty).
pub fn read_manifest<S: ObjectStore>(store: &S) -> Result<Option<ObjStoreManifest>> {
    let Some(bytes) = store.get(MANIFEST_KEY)? else { return Ok(None) };
    if bytes.len() > MAX_MANIFEST_BYTES {
        return Err(PgError::corruption(format!("manifest.json exceeds {MAX_MANIFEST_BYTES} bytes")));
    }
    let text = std::str::from_utf8(&bytes).map_err(|e| PgError::corruption(format!("manifest.json bad UTF-8: {e}")))?;
    Ok(Some(decode_manifest_json(text)?))
}

/// Maximum flush retries while waiting for concurrent deferred commits to quiesce before sync.
const MAX_SYNC_QUIESCE_ATTEMPTS: usize = 8;

/// Unlink any stale `<target>.wal` and `<target>.wal.tmp` sidecars next to `target_path`.
/// Returns `Ok(true)` if at least one file was removed.
pub(crate) fn remove_stale_wal_sidecars(target_path: &Path) -> Result<bool> {
    let mut removed = false;
    for path in [wal_path_for(target_path), wal_tmp_path_for(target_path)] {
        match fs::remove_file(&path) {
            Ok(()) => removed = true,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(PgError::io(
                    &format!("remove stale WAL sidecar \"{}\"", path.display()),
                    &e,
                ));
            }
        }
    }
    Ok(removed)
}

/// Stream the current committed snapshot of `db` into `store`.
/// Rejects encrypted containers with SQLSTATE `0A000` (`REPL-OBJSTORE-ENC`).
pub fn sync_database<S: ObjectStore>(store: &S, db: &Database) -> Result<ObjStoreSyncReport> {
    let container = db.engine().container();
    let snap = {
        let mut chosen = None;
        for _ in 0..MAX_SYNC_QUIESCE_ATTEMPTS {
            container.flush_durable()?;
            let s = container.snapshot();
            if s.pager().deferred_page_count() == 0 {
                chosen = Some(s);
                break;
            }
        }
        chosen.ok_or_else(|| {
            PgError::new(
                SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                format!(
                    "cannot sync database: deferred commits did not quiesce after {MAX_SYNC_QUIESCE_ATTEMPTS} flush attempts"
                ),
            )
        })?
    };
    if let Ok(slots) = read_slots(snap.pager().file(), container.path())
        && slots.iter().any(|s| s.valid().is_some_and(|sb| (sb.feature_flags & FEATURE_ENCRYPTED_PAGES) != 0))
    {
        return Err(encrypted_err());
    }
    sync_snapshot(store, &snap, container.vfs().is_encrypted())
}

/// Stream a [`Snapshot`] into `store` (base snapshot if empty, incremental segment otherwise).
pub fn sync_snapshot<S: ObjectStore>(store: &S, snap: &Snapshot, vfs_encrypted: bool) -> Result<ObjStoreSyncReport> {
    let sb = *snap.superblock();
    if vfs_encrypted || (sb.feature_flags & FEATURE_ENCRYPTED_PAGES) != 0 { return Err(encrypted_err()); }
    if snap.pager().deferred_page_count() > 0 {
        return Err(PgError::new(
            SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
            "cannot sync snapshot while unflushed deferred commits exist; call Container::flush_durable() first",
        ));
    }
    let id = read_identity_from_kv(&snap.directory(), sb.db_uuid.0, sb.commit_seq.0, sb.page_count)?;
    let (kind, base_commit_seq, from_page_count, mut manifest) = match read_manifest(store)? {
        None => (
            SegmentKind::Base,
            0,
            0,
            ObjStoreManifest {
                version: MANIFEST_VERSION,
                db_uuid: sb.db_uuid.0,
                page_size: sb.page_size,
                page_generation: id.page_generation,
                latest_commit_seq: 0,
                segments: Vec::new(),
            },
        ),
        Some(m) => {
            if m.db_uuid != sb.db_uuid.0 || m.page_size != sb.page_size || m.page_generation != id.page_generation {
                return Err(diverged_err("object store source uuid, page_size, or generation mismatch"));
            }
            let last = m.segments.last()
                .ok_or_else(|| PgError::corruption("object store manifest has no segments"))?;
            if sb.commit_seq.0 < last.commit_seq || sb.page_count < last.to_page_count {
                return Err(diverged_err(format!(
                    "source ({}@{}) behind object store ({}@{})",
                    sb.commit_seq.0, sb.page_count, last.commit_seq, last.to_page_count
                )));
            }
            if sb.commit_seq.0 == last.commit_seq {
                return Ok(ObjStoreSyncReport {
                    committed: false,
                    kind: None,
                    commit_seq: sb.commit_seq.0,
                    page_count: sb.page_count,
                    page_generation: id.page_generation,
                    pages_uploaded: 0,
                    pages_deduplicated: 0,
                    pages_skipped: 0,
                    bytes_uploaded: 0,
                    segment_key: None,
                    segment_sha256: None,
                });
            }
            (SegmentKind::Incremental, last.commit_seq, last.to_page_count, m)
        }
    };

    let mut entries = Vec::new();
    let (mut uploaded, mut dedup, mut skipped, mut bytes) = (0u64, 0u64, 0u64, 0u64);
    for page_id in (from_page_count + 1)..=sb.page_count {
        let raw = snap.pager().read_raw(PageId(page_id))?;
        if raw.iter().all(|&b| b == 0)
            || decode_page(sb.page_size, PageId(page_id), &raw)?.kind == PageKind::FreeList
        {
            skipped += 1;
            continue;
        }
        let digest = sha256_bytes(&raw);
        let obj_key = object_key(&digest);
        if store.exists(&obj_key)? {
            dedup += 1;
        } else {
            store.put(&obj_key, &raw)?;
            uploaded += 1;
            bytes += raw.len() as u64;
        }
        entries.push((page_id, digest));
    }

    let hdr = SegmentHeader {
        kind,
        page_size: sb.page_size,
        commit_seq: sb.commit_seq.0,
        base_commit_seq,
        from_page_count,
        to_page_count: sb.page_count,
        page_generation: id.page_generation,
        db_uuid: sb.db_uuid.0,
    };
    let seg_bytes = encode_segment(&hdr, &sb.encode()?, &entries)?;
    let seg_hex = hex32(&sha256_bytes(&seg_bytes));
    let seg_key = format!("segments/{:020}-{seg_hex}.seg", sb.commit_seq.0);
    store.put(&seg_key, &seg_bytes)?;
    bytes += seg_bytes.len() as u64;

    manifest.latest_commit_seq = sb.commit_seq.0;
    manifest.segments.push(SegmentMeta {
        commit_seq: sb.commit_seq.0,
        base_commit_seq,
        kind,
        from_page_count,
        to_page_count: sb.page_count,
        page_generation: id.page_generation,
        page_count_stored: entries.len() as u64,
        key: seg_key.clone(),
        sha256: seg_hex.clone(),
    });
    store.put_atomic(MANIFEST_KEY, encode_manifest_json(&manifest).as_bytes())?;

    Ok(ObjStoreSyncReport {
        committed: true,
        kind: Some(kind),
        commit_seq: sb.commit_seq.0,
        page_count: sb.page_count,
        page_generation: id.page_generation,
        pages_uploaded: uploaded,
        pages_deduplicated: dedup,
        pages_skipped: skipped,
        bytes_uploaded: bytes,
        segment_key: Some(seg_key),
        segment_sha256: Some(seg_hex),
    })
}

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
            let _ = remove_stale_wal_sidecars(target_path)?;
        } else {
            fs::hard_link(&tmp, target_path).map_err(|e| {
                if e.kind() == io::ErrorKind::AlreadyExists {
                    PgError::new(SqlState(*b"58P02"), format!("restore target \"{}\" already exists", target_path.display()))
                } else {
                    PgError::io(&format!("restore to \"{}\"", target_path.display()), &e)
                }
            })?;
            let _ = fs::remove_file(&tmp);
            let _ = remove_stale_wal_sidecars(target_path)?;
        }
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
        Some(p) if cur.base_commit_seq != p.commit_seq || cur.commit_seq <= p.commit_seq => {
            Err(PgError::corruption(format!("segment \"{}\" commit chain broken", cur.key)))
        }
        Some(p) if cur.from_page_count != p.to_page_count || cur.to_page_count < cur.from_page_count => {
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
    use std::io::{Seek, SeekFrom};
    file.seek(SeekFrom::Start(offset))?;
    file.write_all(buf)
}

fn create_temp_file(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
}

fn check_not_symlink(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_symlink() => Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("object store path \"{}\" must not be a symlink", path.display()),
        )),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(PgError::io(&format!("stat object \"{}\"", path.display()), &e)),
    }
}

#[cfg(unix)]
fn sync_directory(dir: &Path) -> io::Result<()> { File::open(dir)?.sync_all() }
#[cfg(not(unix))]
fn sync_directory(_dir: &Path) -> io::Result<()> { Ok(()) }

#[cfg(test)]
mod tests {
    use super::*;
    use pgarbor::{OpenOptions, SessionOptions, StatementResult};
    use pgarbor_storage::container::handle::Container;
    use pgarbor_storage::container::options::CreateOptions;
    use pgarbor_storage::io::{EncryptedVfs, EncryptionKey, OsVfs};
    use std::sync::Arc;

    fn dump_rows(db: &Database, sql: &str) -> Vec<Vec<String>> {
        let mut s = db.session("main", SessionOptions::default()).unwrap();
        s.simple_query(sql).unwrap().into_iter()
            .filter_map(|o| match o.result { StatementResult::Rows { rows, .. } => Some(rows), _ => None })
            .flatten().map(|r| r.into_iter().map(|d| format!("{d:?}")).collect()).collect()
    }

    #[test]
    fn snapshot_incremental_pitr_and_full_restore_match_live_db() {
        let dir = tempfile::tempdir().unwrap();
        let store = LocalObjectStore::new(dir.path().join("objstore"));
        let db = Database::create(dir.path().join("live.pga"), OpenOptions::default()).unwrap();
        {
            let mut s = db.session("main", SessionOptions::default()).unwrap();
            s.simple_query("CREATE TABLE t (id int primary key, body text)").unwrap();
            s.simple_query("INSERT INTO t VALUES (1, 'alpha'), (2, 'beta')").unwrap();
        }
        let seq1 = db.engine().container().commit_seq().0;
        let rows_at_seq1 = dump_rows(&db, "SELECT id, body FROM t ORDER BY id");
        assert_eq!(rows_at_seq1.len(), 2);
        let r1 = sync_database(&store, &db).unwrap();
        assert!(r1.committed && r1.kind == Some(SegmentKind::Base) && r1.commit_seq == seq1);
        assert!(!sync_database(&store, &db).unwrap().committed);
        {
            let mut s = db.session("main", SessionOptions::default()).unwrap();
            s.simple_query("INSERT INTO t VALUES (3, 'gamma')").unwrap();
            s.simple_query("UPDATE t SET body = 'alpha-v2' WHERE id = 1").unwrap();
        }
        let seq2 = db.engine().container().commit_seq().0;
        assert_eq!(sync_database(&store, &db).unwrap().kind, Some(SegmentKind::Incremental));
        {
            let mut s = db.session("main", SessionOptions::default()).unwrap();
            s.simple_query("DELETE FROM t WHERE id = 2").unwrap();
            s.simple_query("INSERT INTO t VALUES (4, 'delta')").unwrap();
        }
        let seq3 = db.engine().container().commit_seq().0;
        let r3 = sync_database(&store, &db).unwrap();
        assert!(r3.committed && r3.kind == Some(SegmentKind::Incremental) && r3.commit_seq == seq3 && seq2 < seq3);
        assert_eq!(verify_store(&store).unwrap().segments_verified, 3);

        let pitr_path = dir.path().join("pitr.pga");
        assert_eq!(restore_to(&store, &pitr_path, Some(seq1)).unwrap().segments_applied, 1);
        let pitr_db = Database::open(&pitr_path, OpenOptions { read_only: true, ..OpenOptions::default() }).unwrap();
        assert_eq!(dump_rows(&pitr_db, "SELECT id, body FROM t ORDER BY id"), rows_at_seq1);
        pitr_db.close().unwrap();

        let live_rows = dump_rows(&db, "SELECT id, body FROM t ORDER BY id");
        assert_eq!(live_rows.len(), 3);
        assert_ne!(live_rows, rows_at_seq1);
        let full_path = dir.path().join("full.pga");
        assert_eq!(restore_to(&store, &full_path, None).unwrap().commit_seq, seq3);
        let full_db = Database::open(&full_path, OpenOptions { read_only: true, ..OpenOptions::default() }).unwrap();
        assert_eq!(dump_rows(&full_db, "SELECT id, body FROM t ORDER BY id"), live_rows);
        full_db.close().unwrap();
        db.close().unwrap();
    }

    #[test]
    fn tamper_and_missing_objects_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        let store = LocalObjectStore::new(dir.path().join("objstore"));
        let db = Database::create(dir.path().join("live.pga"), OpenOptions::default()).unwrap();
        {
            let mut s = db.session("main", SessionOptions::default()).unwrap();
            s.simple_query("CREATE TABLE items (id int primary key, v text)").unwrap();
            s.simple_query("INSERT INTO items VALUES (1, 'hello')").unwrap();
        }
        sync_database(&store, &db).unwrap();
        let manifest = read_manifest(&store).unwrap().unwrap();
        let manifest_raw = store.get(MANIFEST_KEY).unwrap().unwrap();
        let seg_path = store.resolve(&manifest.segments[0].key).unwrap();
        let seg_orig = fs::read(&seg_path).unwrap();
        let seg = decode_segment(&seg_orig, &manifest.segments[0], &manifest).unwrap();
        let obj_path = store.resolve(&object_key(&seg.entries[0].1)).unwrap();
        let out = dir.path().join("corrupt.pga");

        let mut raw = fs::read(&obj_path).unwrap();
        raw[10] ^= 0xFF;
        fs::write(&obj_path, &raw).unwrap();
        assert!(verify_store(&store).is_err() && restore_to(&store, &out, None).is_err() && !out.exists());
        raw[10] ^= 0xFF;
        fs::write(&obj_path, &raw).unwrap();

        let mut bad_seg = seg_orig.clone();
        bad_seg[0] ^= 0xFF;
        fs::write(&seg_path, &bad_seg).unwrap();
        assert!(verify_store(&store).is_err() && restore_to(&store, &out, None).is_err());
        fs::write(&seg_path, &seg_orig).unwrap();

        let bad_manifest = String::from_utf8(manifest_raw.clone())
            .unwrap()
            .replace(&manifest.segments[0].sha256, &"0".repeat(64));
        store.put_atomic(MANIFEST_KEY, bad_manifest.as_bytes()).unwrap();
        assert!(verify_store(&store).is_err() && restore_to(&store, &out, None).is_err());
        store.put_atomic(MANIFEST_KEY, &manifest_raw).unwrap();

        fs::remove_file(&obj_path).unwrap();
        assert!(restore_to(&store, &out, None).is_err() && !out.exists());
        assert!(store.put("../escape", b"x").is_err() && store.get("/abs").is_err());
        db.close().unwrap();
    }

    #[test]
    fn rejects_encrypted_container_with_0a000() {
        let dir = tempfile::tempdir().unwrap();
        let enc_vfs = Arc::new(EncryptedVfs::new(Arc::new(OsVfs), EncryptionKey::from_raw([7u8; 32])));
        let c = Container::create_with(enc_vfs, &dir.path().join("enc.pga"), &CreateOptions::default()).unwrap();
        let store = LocalObjectStore::new(dir.path().join("objstore"));
        let err = sync_snapshot(&store, &c.snapshot(), true).unwrap_err();
        assert_eq!(err.sqlstate.code(), "0A000");
        assert!(err.detail.as_deref().unwrap_or("").contains("REPL-OBJSTORE-ENC"));
    }

    #[test]
    fn restore_refuses_overwrite_and_resolve_rejects_symlinks_and_bad_keys() {
        let dir = tempfile::tempdir().unwrap();
        let store = LocalObjectStore::new(dir.path().join("objstore"));
        let db = Database::create(dir.path().join("live.pga"), OpenOptions::default()).unwrap();
        sync_database(&store, &db).unwrap();
        let target = dir.path().join("out.pga");
        restore_to(&store, &target, None).unwrap();
        assert_eq!(restore_to(&store, &target, None).unwrap_err().sqlstate, SqlState(*b"58P02"));
        let wal_path = wal_path_for(&target);
        let wal_tmp_path = wal_tmp_path_for(&target);
        fs::write(&wal_path, b"stale-wal").unwrap();
        fs::write(&wal_tmp_path, b"stale-wal-tmp").unwrap();
        assert!(restore_to_with_overwrite(&store, &target, None, true).is_ok());
        assert!(!wal_path.exists() && !wal_tmp_path.exists());

        // Non-overwrite restore must fail with 58P02 without deleting an existing DB's WAL sidecar.
        fs::write(&wal_path, b"keep-wal").unwrap();
        assert_eq!(restore_to(&store, &target, None).unwrap_err().sqlstate, SqlState(*b"58P02"));
        assert!(wal_path.exists());
        fs::remove_file(&wal_path).unwrap();

        // Non-overwrite restore into a new path still cleans orphaned stale WAL sidecars.
        let orphan_target = dir.path().join("orphan.pga");
        let orphan_wal = wal_path_for(&orphan_target);
        let orphan_wal_tmp = wal_tmp_path_for(&orphan_target);
        fs::write(&orphan_wal, b"stale").unwrap();
        fs::write(&orphan_wal_tmp, b"stale-tmp").unwrap();
        assert!(restore_to(&store, &orphan_target, None).is_ok());
        assert!(!orphan_wal.exists() && !orphan_wal_tmp.exists());

        // Reject control chars, quotes, symlinks, empty segments, and mismatched latest_commit_seq.
        assert!(validate_key("a\nb").is_err() && validate_key("a\"b").is_err());
        #[cfg(unix)] {
            let link_target = dir.path().join("outside.txt");
            fs::write(&link_target, b"x").unwrap();
            std::os::unix::fs::symlink(&link_target, store.root().join("evil")).unwrap();
            assert!(store.get("evil").unwrap_err().message.contains("symlink"));
        }
        let mut m = read_manifest(&store).unwrap().unwrap();
        m.latest_commit_seq += 1;
        store.put_atomic(MANIFEST_KEY, encode_manifest_json(&m).as_bytes()).unwrap();
        assert!(verify_store(&store).is_err());
        m.segments.clear();
        store.put_atomic(MANIFEST_KEY, encode_manifest_json(&m).as_bytes()).unwrap();
        assert!(verify_store(&store).is_err());
        db.close().unwrap();
    }

    #[test]
    fn rejects_unflushed_deferred_snapshot_with_55000() {
        use pgarbor_common::KvWrite;
        let dir = tempfile::tempdir().unwrap();
        let store = LocalObjectStore::new(dir.path().join("objstore"));
        let db = Database::create(dir.path().join("def.pga"), OpenOptions::default()).unwrap();
        let c = db.engine().container();
        let mut wt = c.begin_write().unwrap();
        let nr = { let mut t = wt.tree(wt.directory_root()); t.put(b"k", b"deferred").unwrap(); t.root() };
        wt.set_directory_root(nr);
        wt.commit_deferred().unwrap();
        assert!(c.snapshot().pager().deferred_page_count() > 0);
        let err = sync_snapshot(&store, &c.snapshot(), false).unwrap_err();
        assert_eq!(err.sqlstate, SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE);
        assert!(sync_database(&store, &db).unwrap().committed);
        assert_eq!(c.snapshot().pager().deferred_page_count(), 0);
        db.close().unwrap();
    }
}
