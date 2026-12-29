use super::*;
use crate::io::MemVfs;

fn assert_send_sync<T: Send + Sync>() {}

#[test]
fn container_is_send_sync() {
    assert_send_sync::<Container>();
}

#[test]
fn create_then_open_round_trip() {
    let vfs = Arc::new(MemVfs::new());
    let path = Path::new("/rt.pga");
    let copts = CreateOptions { sync: SyncMode::Off, ..CreateOptions::default() };
    let c = Container::create_with(vfs.clone(), path, &copts).unwrap();
    let uuid = c.db_uuid();
    assert!(c.recovery_report().created);
    assert_eq!(c.page_size(), copts.page_size);
    c.close().unwrap();
    let o = Container::open_with(vfs, path, &OpenOptions::from_create(&copts)).unwrap();
    assert_eq!(o.db_uuid(), uuid);
    assert!(!o.recovery_report().created);
    assert!(!o.is_poisoned());
}

#[test]
fn create_existing_fails_58p02() {
    let vfs = Arc::new(MemVfs::new());
    let path = Path::new("/dup.pga");
    let copts = CreateOptions { sync: SyncMode::Off, ..CreateOptions::default() };
    let _c = Container::create_with(vfs.clone(), path, &copts).unwrap();
    let before = vfs.read_bytes(path).unwrap();
    let e = Container::create_with(vfs.clone(), path, &copts).unwrap_err();
    assert_eq!(e.sqlstate.code(), "58P02");
    assert_eq!(vfs.read_bytes(path).unwrap(), before);
}

#[test]
fn invalid_page_size_rejected() {
    let vfs = Arc::new(MemVfs::new());
    let copts = CreateOptions { page_size: 5000, sync: SyncMode::Off, ..CreateOptions::default() };
    let e = Container::create_with(vfs, Path::new("/bad.pga"), &copts).unwrap_err();
    assert_eq!(e.sqlstate.code(), "22023");
}

#[test]
fn missing_file_open_fails() {
    let vfs = Arc::new(MemVfs::new());
    let e = Container::open_with(vfs, Path::new("/none.pga"), &OpenOptions::default()).unwrap_err();
    assert_eq!(e.sqlstate.code(), "58P01");
}

#[test]
fn read_only_refuses_writes() {
    let vfs = Arc::new(MemVfs::new());
    let path = Path::new("/ro.pga");
    let copts = CreateOptions { sync: SyncMode::Off, ..CreateOptions::default() };
    Container::create_with(vfs.clone(), path, &copts).unwrap().close().unwrap();
    let o = Container::open_with(vfs, path, &OpenOptions { read_only: true, sync: SyncMode::Off, ..OpenOptions::default() })
        .unwrap();
    assert!(o.is_read_only());
    let e = o.begin_write().expect_err("write must be refused");
    assert_eq!(e.sqlstate.code(), "25006");
}

#[test]
fn verify_full_on_empty_directory() {
    let vfs = Arc::new(MemVfs::new());
    let path = Path::new("/full.pga");
    let copts = CreateOptions { sync: SyncMode::Off, ..CreateOptions::default() };
    Container::create_with(vfs.clone(), path, &copts).unwrap().close().unwrap();
    let o = OpenOptions { verify: VerifyLevel::Full, sync: SyncMode::Off, ..OpenOptions::default() };
    Container::open_with(vfs, path, &o).unwrap();
}

#[derive(Debug)]
struct GateState {
    ops: Vec<&'static str>,
    block_page_write: bool,
    block_sync: bool,
    entered_tx: Option<std::sync::mpsc::Sender<&'static str>>,
    release_rx: Option<Mutex<std::sync::mpsc::Receiver<()>>>,
    fail_page_write: bool,
}

#[derive(Debug)]
struct GatedFile {
    inner: Box<dyn crate::io::FileIo>,
    gate: Arc<Mutex<GateState>>,
    sync_count: Arc<std::sync::atomic::AtomicUsize>,
}

impl GatedFile {
    fn wait_gate(&self, kind: &'static str, block: bool) {
        if !block {
            return;
        }
        let (tx, rx_opt) = {
            let mut g = self.gate.lock().unwrap();
            (g.entered_tx.clone(), g.release_rx.take())
        };
        if let Some(tx) = tx {
            let _ = tx.send(kind);
        }
        if let Some(rx) = rx_opt {
            let _ = rx.lock().unwrap().recv();
            let mut g = self.gate.lock().unwrap();
            g.release_rx = Some(rx);
        }
    }
}

impl crate::io::FileIo for GatedFile {
    fn read_at(&self, o: u64, b: &mut [u8]) -> std::io::Result<usize> {
        self.inner.read_at(o, b)
    }
    fn write_at(&self, o: u64, b: &[u8]) -> std::io::Result<usize> {
        let is_slot = o < (2 * SUPERBLOCK_SLOT_SIZE as u64);
        let (fail, block) = {
            let mut g = self.gate.lock().unwrap();
            g.ops.push(if is_slot { "slot" } else { "page" });
            (!is_slot && g.fail_page_write, !is_slot && g.block_page_write)
        };
        if fail {
            return Err(std::io::Error::from_raw_os_error(28));
        }
        self.wait_gate("page", block);
        self.inner.write_at(o, b)
    }
    fn sync_data(&self) -> std::io::Result<()> {
        let n = self.sync_count.fetch_add(1, Ordering::SeqCst);
        let block = {
            let mut g = self.gate.lock().unwrap();
            g.ops.push("sync");
            g.block_sync
        };
        self.wait_gate(if n == 0 { "sync1" } else { "sync2" }, block);
        self.inner.sync_data()
    }
    fn sync_all(&self) -> std::io::Result<()> {
        self.sync_data()
    }
    fn len(&self) -> std::io::Result<u64> {
        self.inner.len()
    }
    fn set_len(&self, l: u64) -> std::io::Result<()> {
        self.inner.set_len(l)
    }
    fn try_lock(&self, m: crate::io::LockMode) -> std::io::Result<()> {
        self.inner.try_lock(m)
    }
    fn unlock(&self) -> std::io::Result<()> {
        self.inner.unlock()
    }
    fn identity(&self) -> std::io::Result<(u64, u64)> {
        self.inner.identity()
    }
}

#[derive(Debug)]
struct GatedVfs {
    inner: MemVfs,
    gate: Arc<Mutex<GateState>>,
    sync_count: Arc<std::sync::atomic::AtomicUsize>,
}

impl Vfs for GatedVfs {
    fn open(&self, p: &Path, m: crate::io::OpenMode) -> std::io::Result<Box<dyn crate::io::FileIo>> {
        Ok(Box::new(GatedFile {
            inner: self.inner.open(p, m)?,
            gate: self.gate.clone(),
            sync_count: self.sync_count.clone(),
        }))
    }
    fn exists(&self, p: &Path) -> std::io::Result<bool> {
        self.inner.exists(p)
    }
    fn rename(&self, a: &Path, b: &Path) -> std::io::Result<()> {
        self.inner.rename(a, b)
    }
    fn remove_file(&self, p: &Path) -> std::io::Result<()> {
        self.inner.remove_file(p)
    }
    fn sync_dir(&self, d: &Path) -> std::io::Result<()> {
        self.inner.sync_dir(d)
    }
}

fn deferred_put(c: &Container, k: &[u8], v: &[u8]) {
    let mut w = c.begin_write().unwrap();
    let root = w.directory_root();
    let new_root = w.put(root, k, v).unwrap().root;
    w.set_directory_root(new_root);
    w.commit_deferred().unwrap();
}

#[test]
fn flush_durable_does_not_block_commit_deferred_during_pwrite_or_fsync() {
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let gate = Arc::new(Mutex::new(GateState {
        ops: Vec::new(),
        block_page_write: false,
        block_sync: false,
        entered_tx: Some(entered_tx),
        release_rx: Some(Mutex::new(release_rx)),
        fail_page_write: false,
    }));
    let vfs = Arc::new(GatedVfs {
        inner: MemVfs::new(),
        gate: gate.clone(),
        sync_count: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
    });
    let path = Path::new("/nonblock.pga");
    let copts = CreateOptions { sync: SyncMode::Full, cache_pages: 0, ..CreateOptions::default() };
    let c = Container::create_with(vfs.clone(), path, &copts).unwrap();
    deferred_put(&c, b"k1", b"v1");
    {
        let mut g = gate.lock().unwrap();
        g.ops.clear();
        g.block_page_write = true;
        g.block_sync = true;
        vfs.sync_count.store(0, Ordering::SeqCst);
    }

    let c_bg = c.clone();
    let flusher = std::thread::spawn(move || c_bg.flush_durable().unwrap());

    assert_eq!(entered_rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap(), "page");
    // Writer lock MUST be free while deferred pages are being encoded and pwritten.
    deferred_put(&c, b"k2", b"v2");
    release_tx.send(()).unwrap();

    assert_eq!(entered_rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap(), "sync1");
    // Writer lock MUST be free during the first fsync barrier.
    deferred_put(&c, b"k3", b"v3");
    release_tx.send(()).unwrap();

    assert_eq!(entered_rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap(), "sync2");
    // Writer lock MUST be free during write_slot + the second fsync barrier.
    deferred_put(&c, b"k4", b"v4");
    release_tx.send(()).unwrap();

    flusher.join().unwrap();
    // Verify strict crash ordering: page(s) -> sync -> slot -> sync.
    {
        let g = gate.lock().unwrap();
        let first_sync = g.ops.iter().position(|&o| o == "sync").unwrap();
        let slot_pos = g.ops.iter().position(|&o| o == "slot").unwrap();
        let last_sync = g.ops.iter().rposition(|&o| o == "sync").unwrap();
        assert!(first_sync > 0 && first_sync < slot_pos && slot_pos < last_sync, "ops: {:?}", g.ops);
        assert!(g.ops[..first_sync].iter().all(|&o| o == "page"), "ops: {:?}", g.ops);
    }
    // Newer deferred commits (k2..k4) arrived during Phase 2/3, so pending remains true.
    assert!(c.has_pending_durable());

    {
        let mut g = gate.lock().unwrap();
        g.block_page_write = false;
        g.block_sync = false;
    }
    c.flush_durable().unwrap();
    assert!(!c.has_pending_durable());
    c.close().unwrap();

    let reopened = Container::open_with(
        vfs,
        path,
        &OpenOptions { verify: VerifyLevel::Full, sync: SyncMode::Full, ..OpenOptions::default() },
    )
    .unwrap();
    let snap = reopened.snapshot();
    for (k, v) in [(b"k1", b"v1"), (b"k2", b"v2"), (b"k3", b"v3"), (b"k4", b"v4")] {
        assert_eq!(pgarbor_common::KvRead::get(&snap.directory(), k).unwrap(), Some(v.to_vec()));
    }
}

#[test]
fn flush_durable_enospc_keeps_in_flight_readable_and_retries() {
    let gate = Arc::new(Mutex::new(GateState {
        ops: Vec::new(),
        block_page_write: false,
        block_sync: false,
        entered_tx: None,
        release_rx: None,
        fail_page_write: false,
    }));
    let vfs = Arc::new(GatedVfs {
        inner: MemVfs::new(),
        gate: gate.clone(),
        sync_count: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
    });
    let path = Path::new("/enospc_defer.pga");
    let copts = CreateOptions { sync: SyncMode::Full, cache_pages: 0, ..CreateOptions::default() };
    let c = Container::create_with(vfs.clone(), path, &copts).unwrap();
    deferred_put(&c, b"a", b"1");
    deferred_put(&c, b"b", b"2");

    gate.lock().unwrap().fail_page_write = true;
    let err = c.flush_durable().unwrap_err();
    assert_eq!(err.sqlstate.code(), "53100");
    assert!(!c.is_poisoned());
    assert!(c.has_pending_durable());
    // Even with cache_pages == 0, readers still see every in-flight page in memory.
    let snap = c.snapshot();
    assert_eq!(pgarbor_common::KvRead::get(&snap.directory(), b"a").unwrap(), Some(b"1".to_vec()));
    assert_eq!(pgarbor_common::KvRead::get(&snap.directory(), b"b").unwrap(), Some(b"2".to_vec()));
    drop(snap);

    gate.lock().unwrap().fail_page_write = false;
    c.flush_durable().unwrap();
    assert!(!c.has_pending_durable());
    assert_eq!(c.snapshot().pager().deferred_page_count(), 0);
    c.close().unwrap();

    let reopened = Container::open_with(
        vfs,
        path,
        &OpenOptions { verify: VerifyLevel::Full, sync: SyncMode::Full, ..OpenOptions::default() },
    )
    .unwrap();
    let snap = reopened.snapshot();
    assert_eq!(pgarbor_common::KvRead::get(&snap.directory(), b"a").unwrap(), Some(b"1".to_vec()));
    assert_eq!(pgarbor_common::KvRead::get(&snap.directory(), b"b").unwrap(), Some(b"2".to_vec()));
}
