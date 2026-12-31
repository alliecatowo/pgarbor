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
use pgarbor_storage::format::consts::{PageKind, FEATURE_ENCRYPTED_PAGES};
use pgarbor_storage::format::page::decode_page;
use pgarbor_storage::io::{parent_dir, sibling_path};
use pgarbor_storage::wal::{wal_path_for, wal_tmp_path_for};

use crate::meta::{diverged_err, read_identity_from_kv};
use crate::object_store_codec::{
    decode_manifest_json, decode_segment, encode_manifest_json, encode_segment, hex32, object_key,
    sha256_bytes, validate_key, SegmentHeader, MAX_MANIFEST_BYTES,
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
            let durable_seq = container.flush_durable_seq()?;
            let s = container.snapshot();
            if !container.has_pending_durable()
                && s.commit_seq() <= durable_seq
                && s.pager().deferred_page_count() == 0
            {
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

#[path = "object_store_restore.rs"]
mod restore;
pub use restore::{restore_to, restore_to_with_overwrite, verify_store};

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
#[path = "object_store_tests.rs"]
mod tests;
