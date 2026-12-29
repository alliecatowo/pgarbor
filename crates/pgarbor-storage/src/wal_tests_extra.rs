use super::*;

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn os_container_micro_wal_durable_tps_check() {
    let dir = tempfile::tempdir().unwrap();
    let n = 20u32;
    let c_wal = Container::create(
        dir.path().join("tps_wal.pga"),
        &CreateOptions { page_size: 4096, sync: SyncMode::Full, micro_wal: true, ..Default::default() },
    ).unwrap();
    let t_wal = std::time::Instant::now();
    for i in 0..n {
        let mut w = c_wal.begin_write().unwrap();
        let d = w.put(w.directory_root(), format!("k{i}").as_bytes(), b"val").unwrap().root;
        w.set_directory_root(d); w.commit().unwrap();
    }
    let wal_s = t_wal.elapsed().as_secs_f64().max(1e-9);
    c_wal.unlink_wal_clean().unwrap();
    c_wal.close().unwrap();

    let c_cow = Container::create(
        dir.path().join("tps_cow.pga"),
        &CreateOptions { page_size: 4096, sync: SyncMode::Full, micro_wal: false, ..Default::default() },
    ).unwrap();
    let t_cow = std::time::Instant::now();
    for i in 0..n {
        let mut w = c_cow.begin_write().unwrap();
        let d = w.put(w.directory_root(), format!("k{i}").as_bytes(), b"val").unwrap().root;
        w.set_directory_root(d); w.commit().unwrap();
    }
    let cow_s = t_cow.elapsed().as_secs_f64().max(1e-9);
    c_cow.close().unwrap();
    // Disclosure: single-client OsVfs SyncMode::Full (fdatasync/F_FULLFSYNC), 4 KiB pages, n=20.
    eprintln!(
        "Container durable TPS (OsVfs, SyncMode::Full, 4 KiB, n={n}): WAL 1-flush={:.1} TPS ({:.2}ms), CoW 2-flush={:.1} TPS ({:.2}ms)",
        n as f64 / wal_s, wal_s * 1000.0, n as f64 / cow_s, cow_s * 1000.0
    );
}

#[test]
fn a_p0_1_bump_page_generation_under_micro_wal_stays_in_sync() {
    let mem = Arc::new(MemVfs::new());
    let path = Path::new("/bkp_gen.pga");
    let c = Container::create_with(
        mem.clone(), path,
        &CreateOptions { page_size: 4096, sync: SyncMode::Full, micro_wal: true, ..Default::default() },
    ).unwrap();
    let mut w = c.begin_write().unwrap();
    let d = w.put(w.directory_root(), b"before", b"1").unwrap().root;
    w.set_directory_root(d);
    w.commit().unwrap();

    let id = crate::backup::bump_page_generation(&c).unwrap();
    assert_eq!(id.page_generation, 1);
    assert_eq!(c.wal_page_generation(), 1);
    let mut w2 = c.begin_write().unwrap();
    let d2 = w2.put(w2.directory_root(), b"after", b"2").unwrap().root;
    w2.set_directory_root(d2);
    w2.commit().unwrap();
    c.flush_durable().unwrap();
    c.close().unwrap();

    let reopened = Container::open_with(
        mem, path,
        &OpenOptions { sync: SyncMode::Full, micro_wal: true, ..Default::default() },
    ).unwrap();
    assert_eq!(reopened.snapshot().directory().get(b"before").unwrap(), Some(b"1".to_vec()));
    assert_eq!(reopened.snapshot().directory().get(b"after").unwrap(), Some(b"2".to_vec()));
    assert_eq!(reopened.wal_page_generation(), 1);
}

#[test]
fn a_p0_2_open_with_enforces_wal_ro_encrypted_and_checkpoint() {
    let mem = Arc::new(MemVfs::new());
    let path = Path::new("/enforce.pga");
    let wal_path = wal_path_for(path);
    let c = Container::create_with(
        mem.clone(), path,
        &CreateOptions { page_size: 4096, sync: SyncMode::Off, micro_wal: true, ..Default::default() },
    ).unwrap();
    let mut w = c.begin_write().unwrap();
    let d = w.put(w.directory_root(), b"k1", b"v1").unwrap().root;
    w.set_directory_root(d);
    w.commit().unwrap();
    // Simulate crash: drop handle without flushing durable/unlinking WAL.
    drop(c);
    assert!(mem.exists(&wal_path).unwrap());

    // Read-only open must fail closed with 55000 when un-checkpointed frames exist.
    let err = Container::open_with(
        mem.clone(), path,
        &OpenOptions { read_only: true, sync: SyncMode::Off, micro_wal: false, ..Default::default() },
    ).unwrap_err();
    assert_eq!(err.sqlstate.code(), "55000", "unexpected err: {err}");

    // Read-write open with micro_wal=false must checkpoint frames and unlink <path>.wal.
    let rw = Container::open_with(
        mem.clone(), path,
        &OpenOptions { read_only: false, sync: SyncMode::Off, micro_wal: false, ..Default::default() },
    ).unwrap();
    assert!(!mem.exists(&wal_path).unwrap());
    assert_eq!(rw.snapshot().directory().get(b"k1").unwrap(), Some(b"v1".to_vec()));
    rw.close().unwrap();

    // Encrypted container with stray .wal must fail closed with 0A000 even on read-only open.
    let enc_mem = MemVfs::new();
    let enc_vfs = Arc::new(EncryptedVfs::new(enc_mem.clone(), EncryptionKey::from_raw([0x44; 32])));
    let enc_path = Path::new("/enc_stray.pga");
    let enc_c = Container::create_with(enc_vfs.clone(), enc_path, &CreateOptions::default()).unwrap();
    enc_c.close().unwrap();
    let enc_wal = wal_path_for(enc_path);
    enc_mem.write_bytes(&enc_wal, vec![0; WAL_HEADER_LEN]);
    let enc_err = Container::open_with(
        enc_vfs, enc_path,
        &OpenOptions { read_only: true, micro_wal: false, ..Default::default() },
    ).unwrap_err();
    assert_eq!(enc_err.sqlstate.code(), "0A000");
}

#[test]
fn a_p0_3_create_uses_atomic_tmp_and_cleans_up_on_failure() {
    let mem = MemVfs::new();
    let vfs = Arc::new(CountingVfs::new(mem.clone()));
    let sb = sample_sb();
    let path = Path::new("/create_atomic.wal");
    let tmp = sibling_path(path, ".tmp");
    mem.write_bytes(&tmp, vec![0xDE, 0xAD]);
    vfs.fail_rename.store(true, Ordering::Relaxed);
    assert!(MicroWal::create(vfs.clone(), path, sample_hdr(&sb, 0), SyncMode::Full).is_err());
    assert!(!mem.exists(&tmp).unwrap());
    assert!(!mem.exists(path).unwrap());
    vfs.fail_rename.store(false, Ordering::Relaxed);
    let dir_syncs_before = vfs.dir_syncs.load(Ordering::Relaxed);
    let _wal = MicroWal::create(vfs.clone(), path, sample_hdr(&sb, 0), SyncMode::Full).unwrap();
    assert!(vfs.dir_syncs.load(Ordering::Relaxed) > dir_syncs_before);
    assert!(!mem.exists(&tmp).unwrap());
    assert_eq!(mem.read_bytes(path).unwrap().len(), WAL_HEADER_LEN);
}

#[test]
fn a_p1_2_cow_commit_returns_ok_and_poisons_when_post_sync_wal_reset_fails() {
    let mem = MemVfs::new();
    let vfs = Arc::new(CountingVfs::new(mem.clone()));
    let path = Path::new("/post_sync.pga");
    let c = Container::create_with(
        vfs.clone(), path,
        &CreateOptions { page_size: 4096, sync: SyncMode::Full, micro_wal: false, ..Default::default() },
    ).unwrap();
    let sb = c.superblock();
    let v1 = MicroWal::create(
        vfs.clone(), &wal_path_for(path),
        WalHeader { db_uuid: sb.db_uuid, page_size: sb.page_size, base_commit_seq: sb.commit_seq, base_page_generation: 0 },
        SyncMode::Full,
    ).unwrap();
    c.attach_wal(v1, 0);
    // Force the CoW commit path by setting a new wal page_generation, then fail v1 WAL reset rename.
    vfs.fail_rename.store(true, Ordering::Relaxed);
    let mut w = c.begin_write().unwrap();
    let d = w.put(w.directory_root(), b"durable_k", b"durable_v").unwrap().root;
    w.set_directory_root(d);
    w.set_wal_page_generation(1);
    let seq = w.commit().expect("post-sync WAL reset failure must still return Ok(commit_seq)");
    assert_eq!(seq, CommitSeq(2));
    assert!(c.is_poisoned());
    let err = c.begin_write().unwrap_err();
    assert_eq!(err.sqlstate.code(), "58030");
}

#[test]
fn a_p1_1_backup_restore_overwrite_removes_stale_wal_and_tmp() {
    let mem = Arc::new(MemVfs::new());
    let src = Path::new("/src_bkp.pga");
    let bkp = Path::new("/full.pgab");
    let dest = Path::new("/dst_restore.pga");
    let c = Container::create_with(
        mem.clone(), src,
        &CreateOptions { page_size: 4096, sync: SyncMode::Off, ..Default::default() },
    ).unwrap();
    let mut w = c.begin_write().unwrap();
    let d = w.put(w.directory_root(), b"bk", b"bv").unwrap().root;
    w.set_directory_root(d);
    w.commit().unwrap();
    crate::backup::write_backup(
        mem.clone(), &c.snapshot(), bkp, None,
        &crate::backup::BackupOptions { sync: SyncMode::Off, ..Default::default() },
    ).unwrap();
    c.close().unwrap();

    // Pre-populate stale dest, dest.wal, and dest.wal.tmp.
    mem.write_bytes(dest, vec![1, 2, 3]);
    mem.write_bytes(&wal_path_for(dest), vec![4, 5, 6]);
    mem.write_bytes(&wal_tmp_path_for(dest), vec![7, 8, 9]);

    crate::backup::restore_from_backups(
        mem.clone(), dest, bkp, &[], &[],
        &crate::roots::NoNestedRoots,
        &crate::backup::RestoreOptions { overwrite: true, sync: SyncMode::Off, verify: crate::VerifyLevel::None, ..Default::default() },
    ).unwrap();
    assert!(!mem.exists(&wal_path_for(dest)).unwrap());
    assert!(!mem.exists(&wal_tmp_path_for(dest)).unwrap());
    let reopened = Container::open_with(mem, dest, &OpenOptions { sync: SyncMode::Off, ..Default::default() }).unwrap();
    assert_eq!(reopened.snapshot().directory().get(b"bk").unwrap(), Some(b"bv".to_vec()));
}

#[test]
fn a_p1_1_flush_durable_seq_returns_ok_and_poisons_when_wal_reset_fails() {
    let mem = MemVfs::new();
    let vfs = Arc::new(CountingVfs::new(mem));
    let path = Path::new("/flush_wal_reset_fail.pga");
    let c = Container::create_with(
        vfs.clone(), path,
        &CreateOptions { page_size: 4096, sync: SyncMode::Full, micro_wal: false, ..Default::default() },
    ).unwrap();
    let sb = c.superblock();
    let v1 = MicroWal::create(
        vfs.clone(), &wal_path_for(path),
        WalHeader { db_uuid: sb.db_uuid, page_size: sb.page_size, base_commit_seq: sb.commit_seq, base_page_generation: 0 },
        SyncMode::Full,
    ).unwrap();
    c.attach_wal(v1, 0);
    let mut w = c.begin_write().unwrap();
    let d = w.put(w.directory_root(), b"fk", b"fv").unwrap().root;
    w.set_directory_root(d);
    let seq = w.commit().unwrap();
    assert_eq!(seq, CommitSeq(2));
    assert!(c.has_pending_durable());

    // Fail v1 WAL reset rename during flush_durable_seq after the container superblock is durable.
    vfs.fail_rename.store(true, Ordering::Relaxed);
    let durable = c.inner.flush_durable_seq().expect("post-sync WAL reset failure must still return Ok(durable_after)");
    assert_eq!(durable, CommitSeq(2));
    assert!(!c.has_pending_durable());
    assert!(c.is_poisoned());
    let err = c.begin_write().unwrap_err();
    assert_eq!(err.sqlstate.code(), "58030");
}

#[test]
fn a_p1_4_backup_restore_overwrite_unlinks_wal_and_syncs_before_and_after_rename() {
    #[derive(Debug)]
    struct TraceVfs {
        inner: MemVfs,
        ops: Arc<std::sync::Mutex<Vec<String>>>,
    }
    impl Vfs for TraceVfs {
        fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Box<dyn FileIo>> { self.inner.open(path, mode) }
        fn exists(&self, path: &Path) -> io::Result<bool> { self.inner.exists(path) }
        fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
            self.ops.lock().unwrap().push(format!("rename:{}->{}", from.display(), to.display()));
            self.inner.rename(from, to)
        }
        fn rename_noreplace(&self, from: &Path, to: &Path) -> io::Result<()> {
            self.ops.lock().unwrap().push(format!("rename_noreplace:{}->{}", from.display(), to.display()));
            self.inner.rename_noreplace(from, to)
        }
        fn remove_file(&self, path: &Path) -> io::Result<()> {
            self.ops.lock().unwrap().push(format!("remove:{}", path.display()));
            self.inner.remove_file(path)
        }
        fn sync_dir(&self, dir: &Path) -> io::Result<()> {
            self.ops.lock().unwrap().push(format!("sync_dir:{}", dir.display()));
            self.inner.sync_dir(dir)
        }
    }

    let mem = MemVfs::new();
    let ops = Arc::new(std::sync::Mutex::new(Vec::new()));
    let vfs = Arc::new(TraceVfs { inner: mem.clone(), ops: Arc::clone(&ops) });
    let src = Path::new("/src_trace.pga");
    let bkp = Path::new("/full_trace.pgab");
    let dest = Path::new("/dst_trace.pga");
    let c = Container::create_with(
        vfs.clone(), src,
        &CreateOptions { page_size: 4096, sync: SyncMode::Off, ..Default::default() },
    ).unwrap();
    let mut w = c.begin_write().unwrap();
    let d = w.put(w.directory_root(), b"tk", b"tv").unwrap().root;
    w.set_directory_root(d);
    w.commit().unwrap();
    crate::backup::write_backup(
        vfs.clone(), &c.snapshot(), bkp, None,
        &crate::backup::BackupOptions { sync: SyncMode::Off, ..Default::default() },
    ).unwrap();
    c.close().unwrap();

    mem.write_bytes(dest, vec![1, 2, 3]);
    mem.write_bytes(&wal_path_for(dest), vec![4, 5, 6]);
    mem.write_bytes(&wal_tmp_path_for(dest), vec![7, 8, 9]);
    ops.lock().unwrap().clear();

    crate::backup::restore_from_backups(
        vfs, dest, bkp, &[], &[],
        &crate::roots::NoNestedRoots,
        &crate::backup::RestoreOptions { overwrite: true, sync: SyncMode::Full, verify: crate::VerifyLevel::None, ..Default::default() },
    ).unwrap();

    let recorded = ops.lock().unwrap().clone();
    let rename_idx = recorded.iter().position(|o| o.starts_with("rename:") && o.ends_with(&format!("->{}", dest.display()))).unwrap();
    let wal_rm = format!("remove:{}", wal_path_for(dest).display());
    let tmp_rm = format!("remove:{}", wal_tmp_path_for(dest).display());
    let dir_sync = format!("sync_dir:{}", parent_dir(dest).display());
    let before = &recorded[..rename_idx];
    let after = &recorded[rename_idx + 1..];
    let b_wal = before.iter().position(|o| o == &wal_rm).expect("must remove .wal before rename");
    let b_tmp = before.iter().position(|o| o == &tmp_rm).expect("must remove .wal.tmp before rename");
    let b_sync = before.iter().rposition(|o| o == &dir_sync).expect("must sync_dir before rename");
    assert!(b_wal < b_sync && b_tmp < b_sync, "ops before rename: {before:?}");
    let a_wal = after.iter().position(|o| o == &wal_rm).expect("must remove .wal after rename");
    let a_tmp = after.iter().position(|o| o == &tmp_rm).expect("must remove .wal.tmp after rename");
    let a_sync = after.iter().rposition(|o| o == &dir_sync).expect("must sync_dir after rename");
    assert!(a_wal < a_sync && a_tmp < a_sync, "ops after rename: {after:?}");
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn a_p1_4_backup_restore_overwrite_directory_dest_preserves_wal() {
    let dir = tempfile::tempdir().unwrap();
    let vfs = Arc::new(crate::io::OsVfs);
    let src = dir.path().join("src.pga");
    let bkp = dir.path().join("full.pgab");
    let dest = dir.path().join("dest_is_dir.pga");
    std::fs::create_dir(&dest).unwrap();
    let dest_wal = wal_path_for(&dest);
    std::fs::write(&dest_wal, b"keep-me").unwrap();

    let c = Container::create_with(
        vfs.clone(), &src,
        &CreateOptions { page_size: 4096, sync: SyncMode::Off, ..Default::default() },
    ).unwrap();
    crate::backup::write_backup(
        vfs.clone(), &c.snapshot(), &bkp, None,
        &crate::backup::BackupOptions { sync: SyncMode::Off, ..Default::default() },
    ).unwrap();
    c.close().unwrap();

    let err = crate::backup::restore_from_backups(
        vfs, &dest, &bkp, &[], &[],
        &crate::roots::NoNestedRoots,
        &crate::backup::RestoreOptions { overwrite: true, sync: SyncMode::Full, verify: crate::VerifyLevel::None, ..Default::default() },
    ).unwrap_err();
    assert!(!err.message.is_empty());
    assert!(dest.is_dir());
    assert_eq!(std::fs::read(&dest_wal).unwrap(), b"keep-me");
}

#[test]
fn a_p1_5_quiesce_retries_are_bounded_and_return_55000() {
    type SyncHook = Arc<dyn Fn() + Send + Sync>;

    struct HookVfs {
        inner: MemVfs,
        hook: std::sync::Mutex<Option<SyncHook>>,
        hits: Arc<AtomicU64>,
    }
    impl std::fmt::Debug for HookVfs {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("HookVfs").finish()
        }
    }
    impl std::fmt::Debug for HookFile {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("HookFile").finish()
        }
    }
    struct HookFile {
        inner: Box<dyn FileIo>,
        hook: Option<SyncHook>,
        hits: Arc<AtomicU64>,
    }
    impl FileIo for HookFile {
        fn identity(&self) -> io::Result<(u64, u64)> { self.inner.identity() }
        fn read_at(&self, off: u64, buf: &mut [u8]) -> io::Result<usize> { self.inner.read_at(off, buf) }
        fn write_at(&self, off: u64, buf: &[u8]) -> io::Result<usize> { self.inner.write_at(off, buf) }
        fn sync_data(&self) -> io::Result<()> { self.inner.sync_data() }
        fn sync_barrier(&self) -> io::Result<()> {
            if let Some(h) = &self.hook {
                self.hits.fetch_add(1, Ordering::Relaxed);
                h();
            }
            self.inner.sync_barrier()
        }
        fn sync_all(&self) -> io::Result<()> { self.inner.sync_all() }
        fn len(&self) -> io::Result<u64> { self.inner.len() }
        fn set_len(&self, len: u64) -> io::Result<()> { self.inner.set_len(len) }
        fn try_lock(&self, mode: LockMode) -> io::Result<()> { self.inner.try_lock(mode) }
        fn unlock(&self) -> io::Result<()> { self.inner.unlock() }
    }
    impl Vfs for HookVfs {
        fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Box<dyn FileIo>> {
            let hook = self.hook.lock().unwrap().clone();
            Ok(Box::new(HookFile { inner: self.inner.open(path, mode)?, hook, hits: Arc::clone(&self.hits) }))
        }
        fn exists(&self, path: &Path) -> io::Result<bool> { self.inner.exists(path) }
        fn rename(&self, from: &Path, to: &Path) -> io::Result<()> { self.inner.rename(from, to) }
        fn remove_file(&self, path: &Path) -> io::Result<()> { self.inner.remove_file(path) }
        fn sync_dir(&self, dir: &Path) -> io::Result<()> { self.inner.sync_dir(dir) }
    }

    let vfs = Arc::new(HookVfs { inner: MemVfs::new(), hook: std::sync::Mutex::new(None), hits: Arc::new(AtomicU64::new(0)) });
    let path = Path::new("/quiesce_bound.pga");
    let c = Container::create_with(
        vfs.clone(), path,
        &CreateOptions { page_size: 4096, sync: SyncMode::Full, micro_wal: false, ..Default::default() },
    ).unwrap();
    c.close().unwrap();

    // Open with a sync_barrier hook that commits a newer deferred txn on every flush attempt,
    // reproducing concurrent deferred writers that never quiesce.
    let seq = Arc::new(AtomicU64::new(0));
    let c_holder: Arc<std::sync::Mutex<Option<Container>>> = Arc::new(std::sync::Mutex::new(None));
    let holder_ref = Arc::clone(&c_holder);
    let seq_hook = Arc::clone(&seq);
    let active = Arc::new(AtomicBool::new(false));
    let active_hook = Arc::clone(&active);
    *vfs.hook.lock().unwrap() = Some(Arc::new(move || {
        if !active_hook.load(Ordering::Acquire) { return; }
        let c_opt = holder_ref.lock().unwrap().clone();
        if let Some(c_hook) = c_opt {
            let i = seq_hook.fetch_add(1, Ordering::Relaxed);
            let mut w = c_hook.begin_write().unwrap();
            let d = w.put(w.directory_root(), format!("r{i}").as_bytes(), b"v").unwrap().root;
            w.set_directory_root(d);
            w.commit_deferred().unwrap();
        }
    }));
    let c = Container::open_with(
        vfs.clone(), path,
        &OpenOptions { sync: SyncMode::Full, micro_wal: false, ..Default::default() },
    ).unwrap();
    *c_holder.lock().unwrap() = Some(c.clone());
    active.store(true, Ordering::Release);

    // Seed one pending deferred commit and verify all three quiesce loops stop with 55000.
    let mut w = c.begin_write().unwrap();
    let d = w.put(w.directory_root(), b"seed", b"1").unwrap().root;
    w.set_directory_root(d);
    w.commit_deferred().unwrap();

    for (name, res) in [
        ("detach_and_unlink_wal", c.detach_and_unlink_wal()),
        ("update_wal_page_generation", c.update_wal_page_generation(1)),
        ("create_and_attach_wal", c.create_and_attach_wal(1)),
    ] {
        let err = res.unwrap_err();
        assert_eq!(err.sqlstate.code(), "55000", "{name}: unexpected err {err}");
    }
    assert!(vfs.hits.load(Ordering::Relaxed) >= (MAX_WAL_QUIESCE_RETRIES * 3) as u64);
    active.store(false, Ordering::Release);
    *c_holder.lock().unwrap() = None;
    *vfs.hook.lock().unwrap() = None;
    c.flush_durable().unwrap();
}

#[test]
fn a_p2_2_writable_open_without_wal_removes_orphan_wal_tmp() {
    let mem = MemVfs::new();
    let vfs = Arc::new(CountingVfs::new(mem.clone()));
    let path = Path::new("/orphan_tmp.pga");
    let wal_tmp = wal_tmp_path_for(path);
    let c = Container::create_with(
        vfs.clone(), path,
        &CreateOptions { page_size: 4096, sync: SyncMode::Full, micro_wal: false, ..Default::default() },
    ).unwrap();
    c.close().unwrap();

    // Plant an orphan `<path>.wal.tmp` with no `<path>.wal`.
    mem.write_bytes(&wal_tmp, vec![0xBA, 0xAD]);
    assert!(mem.exists(&wal_tmp).unwrap());

    // Read-only open must leave the orphan untouched.
    let ro = Container::open_with(
        vfs.clone(), path,
        &OpenOptions { read_only: true, sync: SyncMode::Full, micro_wal: false, ..Default::default() },
    ).unwrap();
    ro.close().unwrap();
    assert!(mem.exists(&wal_tmp).unwrap());

    // Writable open without micro-WAL removes the orphan and syncs the parent directory.
    let dir_syncs_before = vfs.dir_syncs.load(Ordering::Relaxed);
    let rw = Container::open_with(
        vfs.clone(), path,
        &OpenOptions { read_only: false, sync: SyncMode::Full, micro_wal: false, ..Default::default() },
    ).unwrap();
    assert!(!mem.exists(&wal_tmp).unwrap());
    assert!(vfs.dir_syncs.load(Ordering::Relaxed) > dir_syncs_before);
    rw.close().unwrap();
}
