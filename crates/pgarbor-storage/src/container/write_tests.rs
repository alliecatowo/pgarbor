use super::*;
use crate::container::handle::Container;
use crate::container::options::{CreateOptions, SyncMode};
use crate::io::{FileIo, LockMode, MemVfs, OpenMode, Vfs};
use pgarbor_common::KvRead;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

#[derive(Debug, Default)]
struct Ctl {
    writes: AtomicU64,
    syncs: AtomicU64,
    fail_write: AtomicBool,
    fail_sync: AtomicBool,
}

#[derive(Debug)]
struct CountFile {
    inner: Box<dyn FileIo>,
    ctl: Arc<Ctl>,
}
impl FileIo for CountFile {
    fn read_at(&self, o: u64, b: &mut [u8]) -> io::Result<usize> {
        self.inner.read_at(o, b)
    }
    fn write_at(&self, o: u64, b: &[u8]) -> io::Result<usize> {
        if self.ctl.fail_write.load(Ordering::SeqCst) {
            return Err(io::Error::from_raw_os_error(28));
        }
        self.ctl.writes.fetch_add(1, Ordering::SeqCst);
        self.inner.write_at(o, b)
    }
    fn sync_data(&self) -> io::Result<()> {
        if self.ctl.fail_sync.load(Ordering::SeqCst) {
            return Err(io::Error::from_raw_os_error(5));
        }
        self.ctl.syncs.fetch_add(1, Ordering::SeqCst);
        self.inner.sync_data()
    }
    fn sync_all(&self) -> io::Result<()> {
        self.sync_data()
    }
    fn len(&self) -> io::Result<u64> {
        self.inner.len()
    }
    fn set_len(&self, l: u64) -> io::Result<()> {
        self.inner.set_len(l)
    }
    fn try_lock(&self, m: LockMode) -> io::Result<()> {
        self.inner.try_lock(m)
    }
    fn unlock(&self) -> io::Result<()> {
        self.inner.unlock()
    }
}

#[derive(Debug)]
struct CountVfs {
    inner: MemVfs,
    ctl: Arc<Ctl>,
}
impl Vfs for CountVfs {
    fn open(&self, p: &Path, m: OpenMode) -> io::Result<Box<dyn FileIo>> {
        let f = self.inner.open(p, m)?;
        Ok(Box::new(CountFile { inner: f, ctl: self.ctl.clone() }))
    }
    fn exists(&self, p: &Path) -> io::Result<bool> {
        self.inner.exists(p)
    }
    fn rename(&self, a: &Path, b: &Path) -> io::Result<()> {
        self.inner.rename(a, b)
    }
    fn remove_file(&self, p: &Path) -> io::Result<()> {
        self.inner.remove_file(p)
    }
    fn sync_dir(&self, d: &Path) -> io::Result<()> {
        self.inner.sync_dir(d)
    }
}

fn make(spill: usize) -> (Container, Arc<Ctl>) {
    let ctl = Arc::new(Ctl::default());
    let vfs: Arc<dyn Vfs> = Arc::new(CountVfs { inner: MemVfs::new(), ctl: ctl.clone() });
    let opts = CreateOptions { spill_threshold_bytes: spill, sync: SyncMode::Full, ..CreateOptions::default() };
    let c = Container::create_with(vfs, Path::new("t.pga"), &opts).unwrap();
    (c, ctl)
}

fn put_commit(c: &Container, k: &[u8], v: &[u8]) -> Result<CommitSeq> {
    let mut w = c.begin_write()?;
    let root = w.put(PageId::NONE, k, v)?.root;
    w.set_directory_root(root);
    w.commit()
}

#[test]
fn commit_then_snapshot_sees_data() {
    let (c, _) = make(64 << 20);
    let seq = put_commit(&c, b"k", b"v").unwrap();
    assert_eq!(seq, c.commit_seq());
    assert_eq!(seq.0, 2);
    let snap = c.snapshot();
    assert_eq!(snap.directory().get(b"k").unwrap(), Some(b"v".to_vec()));
}

#[test]
fn drop_without_commit_publishes_nothing() {
    let (c, _) = make(64 << 20);
    let before = c.commit_seq();
    {
        let mut w = c.begin_write().unwrap();
        let r = w.put(PageId::NONE, b"k", b"v").unwrap().root;
        w.set_directory_root(r);
    }
    assert_eq!(c.commit_seq(), before);
    assert_eq!(c.snapshot().directory_root(), PageId::NONE);
    assert!(!c.is_poisoned());
}

#[test]
fn empty_commit_does_no_io() {
    let (c, ctl) = make(64 << 20);
    let w0 = ctl.writes.load(Ordering::SeqCst);
    let s0 = ctl.syncs.load(Ordering::SeqCst);
    let w = c.begin_write().unwrap();
    let seq = w.commit().unwrap();
    assert_eq!(seq, c.commit_seq());
    assert_eq!(ctl.writes.load(Ordering::SeqCst), w0);
    assert_eq!(ctl.syncs.load(Ordering::SeqCst), s0);
}

#[test]
fn tiny_spill_threshold_still_correct() {
    let (c, _) = make(1);
    let mut w = c.begin_write().unwrap();
    let mut root = PageId::NONE;
    for i in 0..300u32 {
        let k = i.to_be_bytes();
        root = w.put(root, &k, &[i as u8; 200]).unwrap().root;
    }
    for i in 0..300u32 {
        assert_eq!(w.get(root, &i.to_be_bytes()).unwrap(), Some(vec![i as u8; 200]));
    }
    w.set_directory_root(root);
    w.commit().unwrap();
    let snap = c.snapshot();
    for i in 0..300u32 {
        assert_eq!(snap.directory().get(&i.to_be_bytes()).unwrap(), Some(vec![i as u8; 200]));
    }
}

#[test]
fn page_write_failure_does_not_poison() {
    let (c, ctl) = make(64 << 20);
    put_commit(&c, b"a", b"1").unwrap();
    ctl.fail_write.store(true, Ordering::SeqCst);
    let err = put_commit(&c, b"b", b"2").unwrap_err();
    assert_eq!(err.sqlstate.code(), "53100");
    assert!(!c.is_poisoned());
    assert_eq!(c.commit_seq().0, 2);
    ctl.fail_write.store(false, Ordering::SeqCst);
    put_commit(&c, b"b", b"2").unwrap();
    assert_eq!(c.commit_seq().0, 3);
}

#[test]
fn sync_failure_poisons() {
    let (c, ctl) = make(64 << 20);
    ctl.fail_sync.store(true, Ordering::SeqCst);
    assert!(put_commit(&c, b"a", b"1").is_err());
    assert!(c.is_poisoned());
    ctl.fail_sync.store(false, Ordering::SeqCst);
    let e = c.begin_write().unwrap_err();
    assert_eq!(e.sqlstate.code(), "58030");
    assert_eq!(c.commit_seq().0, 1);
}

#[test]
fn release_and_reuse_private_pages() {
    let (c, _) = make(64 << 20);
    let mut w = c.begin_write().unwrap();
    let a = w.alloc_page().unwrap();
    assert!(w.is_private(a));
    w.write_page(a, PageKind::Leaf, vec![1, 2, 3]).unwrap();
    w.release_page(a).unwrap();
    assert!(w.release_page(a).is_err());
    assert!(w.read_page(a).is_err());
    assert_eq!(w.alloc_page().unwrap(), a);
    assert!(w.write_page(PageId(0), PageKind::Leaf, vec![]).is_err());
}

#[test]
fn freeze_private_prevents_in_place_overwrite_and_reuse() {
    let (c, _) = make(64 << 20);
    let mut w = c.begin_write().unwrap();
    let r1 = w.put(PageId::NONE, b"k1", b"v1").unwrap().root;
    let released = w.alloc_page().unwrap();
    w.write_page(released, PageKind::Leaf, vec![9; 16]).unwrap();
    w.release_page(released).unwrap();

    let cp = w.checkpoint();
    assert!(!w.is_private(r1));
    assert!(!w.is_private(released));
    assert!(w.write_page(r1, PageKind::Leaf, vec![0; 16]).is_err());
    assert_eq!(w.get(r1, b"k1").unwrap(), Some(b"v1".to_vec()));

    // Released id from before freeze is never reused; modifying the tree copies on write.
    let r2 = w.put(r1, b"k2", b"v2").unwrap().root;
    assert_ne!(r2, r1);
    assert!(r2.0 >= cp.next_page);
    assert_eq!(w.get(r1, b"k2").unwrap(), None);
    assert_eq!(w.get(r2, b"k1").unwrap(), Some(b"v1".to_vec()));
    assert_eq!(w.get(r2, b"k2").unwrap(), Some(b"v2".to_vec()));

    // Releasing a frozen page is accounting-only and leaves it readable.
    w.release_page(r1).unwrap();
    assert_eq!(w.get(r1, b"k1").unwrap(), Some(b"v1".to_vec()));
}

#[test]
fn rollback_to_discards_only_failed_member_pages() {
    let (c, _) = make(1);
    let mut w = c.begin_write().unwrap();
    let mut r1 = PageId::NONE;
    for i in 0..10u32 {
        r1 = w.put(r1, &i.to_be_bytes(), b"good").unwrap().root;
    }
    w.set_directory_root(r1);
    let cp = w.checkpoint();
    assert!(w.spilled_pages() > 0 || w.dirty_pages() > 0);

    // Second member mutates (spilling pages past cp.next_page) then rolls back.
    let mut r2 = r1;
    for i in 10..40u32 {
        r2 = w.put(r2, &i.to_be_bytes(), &[i as u8; 128]).unwrap().root;
    }
    w.set_directory_root(r2);
    w.rollback_to(cp);
    assert_eq!(w.directory_root(), r1);
    assert_eq!(w.next_page, cp.next_page);
    assert_eq!(w.frozen_page(), cp.frozen_page);
    assert_eq!(w.get(r1, &0u32.to_be_bytes()).unwrap(), Some(b"good".to_vec()));
    assert_eq!(w.get(r1, &25u32.to_be_bytes()).unwrap(), None);

    // Third member applies cleanly on top of member 1's frozen root.
    let r3 = w.put(r1, &99u32.to_be_bytes(), b"after").unwrap().root;
    w.set_directory_root(r3);
    w.commit().unwrap();
    let snap = c.snapshot();
    assert_eq!(snap.directory().get(&0u32.to_be_bytes()).unwrap(), Some(b"good".to_vec()));
    assert_eq!(snap.directory().get(&25u32.to_be_bytes()).unwrap(), None);
    assert_eq!(snap.directory().get(&99u32.to_be_bytes()).unwrap(), Some(b"after".to_vec()));
}
