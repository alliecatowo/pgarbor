use super::*;
use crate::format::consts::PageKind;
use crate::format::page::encode_page;
use crate::io::{LockMode, MemFile};
use pgarbor_common::{CommitSeq, SqlState};
use std::sync::atomic::AtomicUsize;

/// `MemFile` wrapper that counts `write_at` calls (shared counter) and can fail every write
/// with ENOSPC.
#[derive(Debug)]
struct TestIo {
    inner: MemFile,
    writes: Arc<AtomicUsize>,
    fail_writes: bool,
}

impl FileIo for TestIo {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> std::io::Result<usize> {
        self.inner.read_at(offset, buf)
    }
    fn write_at(&self, offset: u64, buf: &[u8]) -> std::io::Result<usize> {
        self.writes.fetch_add(1, Ordering::Relaxed);
        if self.fail_writes {
            return Err(std::io::Error::from_raw_os_error(28));
        }
        self.inner.write_at(offset, buf)
    }
    fn sync_data(&self) -> std::io::Result<()> {
        self.inner.sync_data()
    }
    fn sync_all(&self) -> std::io::Result<()> {
        self.inner.sync_all()
    }
    fn len(&self) -> std::io::Result<u64> {
        self.inner.len()
    }
    fn set_len(&self, len: u64) -> std::io::Result<()> {
        self.inner.set_len(len)
    }
    fn try_lock(&self, mode: LockMode) -> std::io::Result<()> {
        self.inner.try_lock(mode)
    }
    fn unlock(&self) -> std::io::Result<()> {
        self.inner.unlock()
    }
}

const PS: u32 = 4096;

fn new_pager(writes: Arc<AtomicUsize>, fail: bool, cache_pages: usize) -> Pager {
    let io = TestIo { inner: MemFile::new(), writes, fail_writes: fail };
    Pager::new(Box::new(io), PathBuf::from("test.pga"), PS, cache_pages)
}

fn sample_page(id: u64, fill: u8) -> Page {
    Page { id: PageId(id), kind: PageKind::Leaf, commit_seq: CommitSeq(1), payload: vec![fill; 100] }
}

fn encoded(id: u64, fill: u8) -> (PageId, Vec<u8>) {
    (PageId(id), encode_page(PS, &sample_page(id, fill)).expect("encode"))
}

#[test]
fn pages_written_out_of_order_read_back_identically() {
    let pager = new_pager(Arc::new(AtomicUsize::new(0)), false, 8);
    let mut batch = vec![encoded(3, 0x33), encoded(1, 0x11), encoded(2, 0x22)];
    pager.write_pages(&mut batch).expect("write");
    for (id, fill) in [(1u64, 0x11u8), (2, 0x22), (3, 0x33)] {
        let got = pager.read_page(PageId(id)).expect("read");
        assert_eq!(*got, sample_page(id, fill));
    }
    let uncached = pager.read_page_uncached(PageId(2)).expect("uncached read");
    assert_eq!(uncached, sample_page(2, 0x22));
    let stats = pager.stats().expect("stats");
    assert_eq!(stats.page_writes, 3);
    assert_eq!(stats.bytes_written, 3 * PS as u64);
    assert_eq!(stats.page_reads, 4);
    assert_eq!(stats.cache.resident, 3);
}

#[test]
fn consecutive_pages_use_one_write_call() {
    let writes = Arc::new(AtomicUsize::new(0));
    let pager = new_pager(writes.clone(), false, 0);
    let mut batch = vec![encoded(1, 1), encoded(2, 2), encoded(3, 3)];
    pager.write_pages(&mut batch).expect("write");
    assert_eq!(writes.load(Ordering::Relaxed), 1);
    // A gap starts a second run.
    let mut gapped = vec![encoded(10, 4), encoded(11, 5), encoded(20, 6)];
    pager.write_pages(&mut gapped).expect("write gapped");
    assert_eq!(writes.load(Ordering::Relaxed), 3);
    assert_eq!(*pager.read_page(PageId(20)).expect("read"), sample_page(20, 6));
}

#[test]
fn write_batch_respects_one_mib_run_limit() {
    let writes = Arc::new(AtomicUsize::new(0));
    let pager = new_pager(writes.clone(), false, 0);
    // 300 consecutive 4 KiB pages; a run holds at most 256 pages (1 MiB), so two writes.
    let mut batch: Vec<(PageId, Vec<u8>)> = (1..=300u64).map(|i| encoded(i, (i % 200) as u8)).collect();
    pager.write_pages(&mut batch).expect("write");
    assert_eq!(writes.load(Ordering::Relaxed), 2);
    assert_eq!(*pager.read_page(PageId(300)).expect("read"), sample_page(300, (300 % 200) as u8));
}

#[test]
fn enospc_on_write_is_disk_full_with_hint() {
    let pager = new_pager(Arc::new(AtomicUsize::new(0)), true, 0);
    let mut batch = vec![encoded(1, 1)];
    let err = pager.write_pages(&mut batch).expect_err("must fail");
    assert_eq!(err.sqlstate, SqlState::DISK_FULL);
    assert_eq!(err.sqlstate.code(), "53100");
    assert_eq!(err.hint.as_deref(), Some("Check free disk space."));
}

#[test]
fn wrong_length_buffer_is_internal_and_writes_nothing() {
    let writes = Arc::new(AtomicUsize::new(0));
    let pager = new_pager(writes.clone(), false, 0);
    let mut batch = vec![encoded(1, 1), (PageId(2), vec![0u8; 10])];
    let err = pager.write_pages(&mut batch).expect_err("must fail");
    assert_eq!(err.sqlstate, SqlState::INTERNAL_ERROR);
    assert_eq!(writes.load(Ordering::Relaxed), 0);
}

#[test]
fn corrupt_byte_is_detected_as_xx001() {
    let pager = new_pager(Arc::new(AtomicUsize::new(0)), false, 0);
    let mut batch = vec![encoded(1, 0x11), encoded(2, 0x22), encoded(3, 0x33)];
    pager.write_pages(&mut batch).expect("write");
    // Overwrite payload byte 8 of page 2 (the payload starts at offset 32 within the page).
    let off = page_offset(PS, PageId(2)) + 40;
    pager.file().write_at(off, &[0xAB]).expect("corrupt");
    let err = pager.read_page(PageId(2)).expect_err("corrupt page must fail");
    assert_eq!(err.sqlstate.code(), "XX001");
    // Neighbouring pages are unaffected.
    assert_eq!(*pager.read_page(PageId(1)).expect("page 1"), sample_page(1, 0x11));
}

#[test]
fn read_beyond_eof_is_invalid_page() {
    let pager = new_pager(Arc::new(AtomicUsize::new(0)), false, 4);
    let mut batch = vec![encoded(1, 1), encoded(2, 2), encoded(3, 3)];
    pager.write_pages(&mut batch).expect("write");
    let err = pager.read_page(PageId(4)).expect_err("beyond EOF");
    assert_eq!(err.sqlstate.code(), "XX001");
    assert_eq!(err.detail.as_deref(), Some("page lies beyond end of file"));
    let none = pager.read_page(PageId::NONE).expect_err("null id");
    assert_eq!(none.detail.as_deref(), Some("null page reference"));
}

#[test]
fn read_slot_on_empty_file_is_zeros() {
    let pager = new_pager(Arc::new(AtomicUsize::new(0)), false, 0);
    let s0 = pager.read_slot(0).expect("slot 0");
    assert_eq!(s0.len(), SUPERBLOCK_SLOT_SIZE);
    assert!(s0.iter().all(|&b| b == 0));
    let s1 = pager.read_slot(1).expect("slot 1");
    assert!(s1.iter().all(|&b| b == 0));
    assert!(pager.read_slot(2).is_err());
}

#[test]
fn slot_roundtrip_and_length_checks() {
    let pager = new_pager(Arc::new(AtomicUsize::new(0)), false, 0);
    let mut image = vec![0u8; SUPERBLOCK_SLOT_SIZE];
    image[0] = 0x5A;
    image[SUPERBLOCK_SLOT_SIZE - 1] = 0xA5;
    pager.write_slot(1, &image).expect("write slot");
    assert_eq!(pager.read_slot(1).expect("read slot"), image);
    assert_eq!(pager.read_slot(0).expect("slot 0"), vec![0u8; SUPERBLOCK_SLOT_SIZE]);
    let short = pager.write_slot(0, &image[..10]).expect_err("short image");
    assert_eq!(short.sqlstate, SqlState::INTERNAL_ERROR);
}

#[test]
fn read_raw_zero_fills_past_eof() {
    let pager = new_pager(Arc::new(AtomicUsize::new(0)), false, 0);
    let mut batch = vec![encoded(1, 0x77)];
    pager.write_pages(&mut batch).expect("write");
    let raw = pager.read_raw(PageId(2)).expect("raw read past EOF");
    assert_eq!(raw.len(), PS as usize);
    assert!(raw.iter().all(|&b| b == 0));
    let raw1 = pager.read_raw(PageId(1)).expect("raw page 1");
    assert_eq!(raw1, batch[0].1);
}

#[test]
fn file_len_set_len_and_sync_counts() {
    let pager = new_pager(Arc::new(AtomicUsize::new(0)), false, 0);
    pager.set_len(file_len_for(PS, 2)).expect("set_len");
    assert_eq!(pager.file_len().expect("len"), file_len_for(PS, 2));
    pager.sync_data().expect("sync_data");
    pager.sync_all().expect("sync_all");
    assert_eq!(pager.stats().expect("stats").syncs, 2);
}

#[test]
fn deferred_thresholds_and_in_flight_handoff() {
    assert_eq!(DEFERRED_FLUSH_BYTES, 64 * 1024 * 1024);
    assert_eq!(DEFERRED_WAKE_BYTES, 32 * 1024 * 1024);

    let pager = new_pager(Arc::new(AtomicUsize::new(0)), false, 0);
    let mut pages = DeferredShardMap::default();
    pages.insert(1, Arc::new(sample_page(1, 0xA1)));
    pages.insert(2, Arc::new(sample_page(2, 0xB2)));
    assert_eq!(pager.stage_deferred(pages), 2 * PS as u64);
    assert_eq!(pager.deferred_page_count(), 2);
    assert_eq!(pager.in_flight_page_count(), 0);

    // Move into in_flight: buffered bytes drop to 0 while pages stay readable with cache disabled.
    assert_eq!(pager.take_deferred_to_in_flight(), 2);
    assert_eq!(pager.deferred_bytes(), 0);
    assert_eq!(pager.in_flight_page_count(), 2);
    assert_eq!(pager.deferred_page_count(), 2);
    assert_eq!(*pager.read_page(PageId(1)).unwrap(), sample_page(1, 0xA1));
    assert_eq!(pager.read_page_uncached(PageId(2)).unwrap(), sample_page(2, 0xB2));

    // Flush writes in_flight pages to disk and clears both maps.
    assert_eq!(pager.flush_deferred_detached().unwrap(), 2);
    assert_eq!(pager.deferred_page_count(), 0);
    assert_eq!(pager.in_flight_page_count(), 0);
    assert_eq!(*pager.read_page(PageId(1)).unwrap(), sample_page(1, 0xA1));
}

#[test]
fn write_dirty_pages_coalesces_runs_and_validates_before_writing() {
    let writes = Arc::new(AtomicUsize::new(0));
    let pager = new_pager(writes.clone(), false, 0);
    let mut bad = DeferredShardMap::default();
    bad.insert(1, Arc::new(sample_page(1, 0x11)));
    bad.insert(2, Arc::new(sample_page(9, 0x22)));
    assert!(pager.write_dirty_pages(&bad).is_err());
    assert_eq!(writes.load(Ordering::Relaxed), 0);

    let mut dirty = DeferredShardMap::default();
    dirty.insert(1, Arc::new(sample_page(1, 0x11)));
    dirty.insert(2, Arc::new(sample_page(2, 0x22)));
    dirty.insert(3, Arc::new(sample_page(3, 0x33)));
    dirty.insert(7, Arc::new(sample_page(7, 0x77)));
    pager.write_dirty_pages(&dirty).unwrap();
    assert_eq!(writes.load(Ordering::Relaxed), 2);
    for (id, fill) in [(1u64, 0x11u8), (2, 0x22), (3, 0x33), (7, 0x77)] {
        assert_eq!(*pager.read_page(PageId(id)).unwrap(), sample_page(id, fill));
    }
}
