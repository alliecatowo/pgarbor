use pgarbor_common::{CommitSeq, KvRead, PageId};
use pgarbor_storage::{
    CompactOptions, Container, CreateOptions, ExportBuilder, ExportOptions, FileIo, LockMode, MemVfs,
    NoNestedRoots, OpenMode, OpenOptions, SyncMode, Vfs,
};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

#[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
#[test]
fn os_rename_noreplace_succeeds_and_refuses_existing_without_clobber() {
    use pgarbor_storage::OsVfs;

    let dir = tempfile::tempdir().unwrap();
    let vfs = OsVfs;

    // Normal path: rename_noreplace publishes to an absent destination.
    let src = dir.path().join("fresh.pga");
    let dst = dir.path().join("published.pga");
    std::fs::write(&src, b"fresh-export-payload").unwrap();

    vfs.rename_noreplace(&src, &dst).unwrap();
    assert!(!src.exists());
    assert_eq!(std::fs::read(&dst).unwrap(), b"fresh-export-payload");

    // Failure path: existing destination returns AlreadyExists without clobbering either file.
    let contender = dir.path().join("contender.pga");
    std::fs::write(&contender, b"contender-payload").unwrap();

    let err = vfs.rename_noreplace(&contender, &dst).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
    assert_eq!(std::fs::read(&dst).unwrap(), b"fresh-export-payload");
    assert_eq!(std::fs::read(&contender).unwrap(), b"contender-payload");

    // Also exercise real OsFile::sync_data (F_FULLFSYNC on macOS/iOS).
    let sync_path = dir.path().join("durability.bin");
    let file = vfs.open(&sync_path, OpenMode::CreateNew).unwrap();
    file.write_all_at(0, b"durable-bytes").unwrap();
    file.sync_data().unwrap();
    file.sync_all().unwrap();
    vfs.sync_dir(dir.path()).unwrap();
}

#[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
#[test]
fn export_finish_refuses_existing_dest_and_cleans_temp_file() {
    use pgarbor_storage::container::EXPORT_TEMP_SUFFIX;
    use pgarbor_storage::io::sibling_path;
    use pgarbor_storage::OsVfs;

    let dir = tempfile::tempdir().unwrap();
    let vfs: Arc<dyn Vfs> = Arc::new(OsVfs);

    // Failure path: destination appears after ExportBuilder::create; finish must fail with 58P02,
    // leave the existing destination untouched, and remove the .export-tmp file.
    let dest = dir.path().join("existing.pga");
    let tmp = sibling_path(&dest, EXPORT_TEMP_SUFFIX);
    let mut builder = ExportBuilder::create(vfs.clone(), &dest, &ExportOptions::default()).unwrap();
    let root = builder.put(PageId::NONE, b"k", b"new-export").unwrap();
    assert!(tmp.exists());

    std::fs::write(&dest, b"original-destination-bytes").unwrap();

    let err = builder.finish(root).unwrap_err();
    assert_eq!(err.sqlstate.code(), "58P02");
    assert_eq!(std::fs::read(&dest).unwrap(), b"original-destination-bytes");
    assert!(!tmp.exists(), ".export-tmp must be cleaned up on publication refusal");

    // Normal path: real OsVfs ExportBuilder with SyncMode::Full publishes cleanly to an absent dest.
    let dest_ok = dir.path().join("clean.pga");
    let tmp_ok = sibling_path(&dest_ok, EXPORT_TEMP_SUFFIX);
    let mut ok_builder = ExportBuilder::create(vfs.clone(), &dest_ok, &ExportOptions::default()).unwrap();
    let ok_root = ok_builder.put(PageId::NONE, b"hello", b"macos-durable").unwrap();
    let report = ok_builder.finish(ok_root).unwrap();
    assert_eq!(report.path, dest_ok);
    assert!(!tmp_ok.exists());

    let opened = Container::open(&dest_ok, &OpenOptions::default()).unwrap();
    assert_eq!(
        opened.snapshot().directory().get(b"hello").unwrap(),
        Some(b"macos-durable".to_vec())
    );
}

#[derive(Debug)]
struct FailCompactionSyncDirVfs {
    inner: MemVfs,
    fail_sync_dir: AtomicBool,
    sync_dir_attempts: AtomicUsize,
    lock_held_during_sync_dir: AtomicBool,
    db_path: PathBuf,
}

impl Vfs for FailCompactionSyncDirVfs {
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Box<dyn FileIo>> {
        self.inner.open(path, mode)
    }
    fn exists(&self, path: &Path) -> io::Result<bool> {
        self.inner.exists(path)
    }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.inner.rename(from, to)
    }
    fn rename_noreplace(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.inner.rename_noreplace(from, to)
    }
    fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.inner.remove_file(path)
    }
    fn sync_dir(&self, dir: &Path) -> io::Result<()> {
        if self.fail_sync_dir.load(Ordering::SeqCst) {
            self.sync_dir_attempts.fetch_add(1, Ordering::SeqCst);
            let probe = self.inner.open(&self.db_path, OpenMode::ReadWrite)?;
            let locked = matches!(
                probe.try_lock(LockMode::Exclusive),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock
            );
            self.lock_held_during_sync_dir.store(locked, Ordering::SeqCst);
            return Err(io::Error::other("injected compaction sync_dir failure"));
        }
        self.inner.sync_dir(dir)
    }
}

#[test]
fn compaction_sync_dir_failure_poisons_without_publishing_new_seq() {
    let db_path = PathBuf::from("/db/compact-durability.pga");
    let vfs = Arc::new(FailCompactionSyncDirVfs {
        inner: MemVfs::new(),
        fail_sync_dir: AtomicBool::new(false),
        sync_dir_attempts: AtomicUsize::new(0),
        lock_held_during_sync_dir: AtomicBool::new(false),
        db_path: db_path.clone(),
    });

    let container = Container::create_with(
        vfs.clone(),
        &db_path,
        &CreateOptions { sync: SyncMode::Full, ..CreateOptions::default() },
    )
    .unwrap();

    {
        let mut w = container.begin_write().unwrap();
        let dir = w.put(w.directory_root(), b"k1", b"v1").unwrap().root;
        w.set_directory_root(dir);
        w.commit().unwrap();
    }

    let seq_before = container.commit_seq();
    vfs.fail_sync_dir.store(true, Ordering::SeqCst);

    let err = container.compact(&NoNestedRoots, &CompactOptions::default()).unwrap_err();
    assert_eq!(err.sqlstate.code(), "58030");
    assert_eq!(vfs.sync_dir_attempts.load(Ordering::SeqCst), 1);
    assert!(
        vfs.lock_held_during_sync_dir.load(Ordering::SeqCst),
        "compacted file must stay exclusively locked while sync_dir runs"
    );
    assert!(container.is_poisoned(), "failed sync_dir must poison the container");
    assert_eq!(
        container.commit_seq(),
        seq_before,
        "unsynced compaction commit_seq must not be exposed to concurrent readers"
    );

    // Concurrent snapshots still see the pre-compaction durable state, while writes/compacts fail.
    let snap = container.snapshot();
    assert_eq!(snap.commit_seq(), seq_before);
    assert_eq!(snap.directory().get(b"k1").unwrap(), Some(b"v1".to_vec()));
    assert_eq!(container.begin_write().unwrap_err().sqlstate.code(), "58030");
    assert_eq!(
        container.compact(&NoNestedRoots, &CompactOptions::default()).unwrap_err().sqlstate.code(),
        "58030"
    );

    // Reopening recovers cleanly to the complete renamed file on disk.
    drop(snap);
    drop(container);
    vfs.fail_sync_dir.store(false, Ordering::SeqCst);
    let reopened = Container::open_with(vfs, &db_path, &OpenOptions::default()).unwrap();
    assert_eq!(reopened.commit_seq(), CommitSeq(seq_before.0 + 1));
    assert_eq!(reopened.snapshot().directory().get(b"k1").unwrap(), Some(b"v1".to_vec()));
}

#[derive(Debug)]
struct CheckExportSyncDirLockVfs {
    inner: MemVfs,
    dest_path: PathBuf,
    fail_sync_dir: AtomicBool,
    sync_dir_calls: AtomicUsize,
    exclusive_lock_held: AtomicBool,
    shared_lock_blocked: AtomicBool,
}

impl Vfs for CheckExportSyncDirLockVfs {
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Box<dyn FileIo>> {
        self.inner.open(path, mode)
    }
    fn exists(&self, path: &Path) -> io::Result<bool> {
        self.inner.exists(path)
    }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.inner.rename(from, to)
    }
    fn rename_noreplace(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.inner.rename_noreplace(from, to)
    }
    fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.inner.remove_file(path)
    }
    fn sync_dir(&self, dir: &Path) -> io::Result<()> {
        self.sync_dir_calls.fetch_add(1, Ordering::SeqCst);
        let probe = self.inner.open(&self.dest_path, OpenMode::ReadWrite)?;
        let excl_blocked = matches!(
            probe.try_lock(LockMode::Exclusive),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock
        );
        let shared_blocked = matches!(
            probe.try_lock(LockMode::Shared),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock
        );
        self.exclusive_lock_held.store(excl_blocked, Ordering::SeqCst);
        self.shared_lock_blocked.store(shared_blocked, Ordering::SeqCst);
        if self.fail_sync_dir.load(Ordering::SeqCst) {
            return Err(io::Error::other("injected export sync_dir failure"));
        }
        self.inner.sync_dir(dir)
    }
}

#[test]
fn export_finish_holds_lock_through_sync_dir() {
    // Success path: exclusive lock stays held through sync_dir and is released once finish returns.
    let dest = PathBuf::from("/exports/out.pga");
    let vfs = Arc::new(CheckExportSyncDirLockVfs {
        inner: MemVfs::new(),
        dest_path: dest.clone(),
        fail_sync_dir: AtomicBool::new(false),
        sync_dir_calls: AtomicUsize::new(0),
        exclusive_lock_held: AtomicBool::new(false),
        shared_lock_blocked: AtomicBool::new(false),
    });

    let mut builder = ExportBuilder::create(
        vfs.clone(),
        &dest,
        &ExportOptions { sync: SyncMode::Full, ..ExportOptions::default() },
    )
    .unwrap();
    let root = builder.put(PageId::NONE, b"export-key", b"export-val").unwrap();
    let report = builder.finish(root).unwrap();
    assert_eq!(report.path, dest);
    assert_eq!(vfs.sync_dir_calls.load(Ordering::SeqCst), 1);
    assert!(
        vfs.exclusive_lock_held.load(Ordering::SeqCst),
        "published export file must remain exclusively locked during sync_dir"
    );
    assert!(
        vfs.shared_lock_blocked.load(Ordering::SeqCst),
        "shared lock contender must block while export holds lock through sync_dir"
    );

    // After finish returns, the lock is released and the container opens cleanly.
    let probe = vfs.inner.open(&dest, OpenMode::ReadWrite).unwrap();
    probe.try_lock(LockMode::Exclusive).unwrap();
    drop(probe);

    let opened = Container::open_with(Arc::new(vfs.inner.clone()), &dest, &OpenOptions::default()).unwrap();
    assert_eq!(
        opened.snapshot().directory().get(b"export-key").unwrap(),
        Some(b"export-val".to_vec())
    );
    drop(opened);

    // Failure path: if sync_dir fails, lock was still held during sync_dir and released on Err.
    let dest_fail = PathBuf::from("/exports/out-fail.pga");
    let fail_vfs = Arc::new(CheckExportSyncDirLockVfs {
        inner: MemVfs::new(),
        dest_path: dest_fail.clone(),
        fail_sync_dir: AtomicBool::new(true),
        sync_dir_calls: AtomicUsize::new(0),
        exclusive_lock_held: AtomicBool::new(false),
        shared_lock_blocked: AtomicBool::new(false),
    });
    let mut b2 = ExportBuilder::create(
        fail_vfs.clone(),
        &dest_fail,
        &ExportOptions { sync: SyncMode::Full, ..ExportOptions::default() },
    )
    .unwrap();
    let r2 = b2.put(PageId::NONE, b"k", b"v").unwrap();
    let err = b2.finish(r2).unwrap_err();
    assert_eq!(err.sqlstate.code(), "58030");
    assert_eq!(fail_vfs.sync_dir_calls.load(Ordering::SeqCst), 1);
    assert!(fail_vfs.exclusive_lock_held.load(Ordering::SeqCst));
    let probe2 = fail_vfs.inner.open(&dest_fail, OpenMode::ReadWrite).unwrap();
    probe2.try_lock(LockMode::Exclusive).unwrap();
}
