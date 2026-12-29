use super::*;
use crate::container::{CreateOptions, OpenOptions, SyncMode};
use crate::format::consts::{PageKind, FEATURE_ENCRYPTED_PAGES, FEATURE_ROW_PLACEMENT};
use crate::format::page::{encode_page, Page};
use crate::io::{EncryptedVfs, EncryptionKey, LockMode, MemVfs, OpenMode};
use pgarbor_common::KvRead;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64};

#[derive(Debug)]
struct CountingVfs {
    inner: MemVfs,
    writes: Arc<AtomicU64>,
    syncs: Arc<AtomicU64>,
    dir_syncs: Arc<AtomicU64>,
    fail_rename: Arc<AtomicBool>,
    fail_sync_dir: Arc<AtomicBool>,
}

impl CountingVfs {
    fn new(inner: MemVfs) -> Self {
        Self {
            inner,
            writes: Arc::new(AtomicU64::new(0)),
            syncs: Arc::new(AtomicU64::new(0)),
            dir_syncs: Arc::new(AtomicU64::new(0)),
            fail_rename: Arc::new(AtomicBool::new(false)),
            fail_sync_dir: Arc::new(AtomicBool::new(false)),
        }
    }
}

#[derive(Debug)]
struct CountingFile { inner: Box<dyn FileIo>, writes: Arc<AtomicU64>, syncs: Arc<AtomicU64> }

impl FileIo for CountingFile {
    fn identity(&self) -> io::Result<(u64, u64)> { self.inner.identity() }
    fn read_at(&self, off: u64, buf: &mut [u8]) -> io::Result<usize> { self.inner.read_at(off, buf) }
    fn write_at(&self, off: u64, buf: &[u8]) -> io::Result<usize> { self.writes.fetch_add(1, Ordering::Relaxed); self.inner.write_at(off, buf) }
    fn sync_data(&self) -> io::Result<()> { self.syncs.fetch_add(1, Ordering::Relaxed); self.inner.sync_data() }
    fn sync_barrier(&self) -> io::Result<()> { self.syncs.fetch_add(1, Ordering::Relaxed); self.inner.sync_barrier() }
    fn sync_all(&self) -> io::Result<()> { self.inner.sync_all() }
    fn len(&self) -> io::Result<u64> { self.inner.len() }
    fn set_len(&self, len: u64) -> io::Result<()> { self.inner.set_len(len) }
    fn try_lock(&self, mode: LockMode) -> io::Result<()> { self.inner.try_lock(mode) }
    fn unlock(&self) -> io::Result<()> { self.inner.unlock() }
}

impl Vfs for CountingVfs {
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Box<dyn FileIo>> {
        Ok(Box::new(CountingFile { inner: self.inner.open(path, mode)?, writes: Arc::clone(&self.writes), syncs: Arc::clone(&self.syncs) }))
    }
    fn exists(&self, path: &Path) -> io::Result<bool> { self.inner.exists(path) }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        if self.fail_rename.load(Ordering::Relaxed) {
            return Err(io::Error::other("injected rename failure"));
        }
        self.inner.rename(from, to)
    }
    fn remove_file(&self, path: &Path) -> io::Result<()> { self.inner.remove_file(path) }
    fn sync_dir(&self, dir: &Path) -> io::Result<()> {
        self.dir_syncs.fetch_add(1, Ordering::Relaxed);
        if self.fail_sync_dir.load(Ordering::Relaxed) {
            return Err(io::Error::other("injected sync_dir failure"));
        }
        self.inner.sync_dir(dir)
    }
}

fn sample_sb() -> Superblock { Superblock::new_empty(4096, DatabaseUuid([0x42; 16]), 1_700_000_000_000) }
fn sample_hdr(sb: &Superblock, page_gen: u64) -> WalHeader {
    WalHeader { db_uuid: sb.db_uuid, page_size: sb.page_size, base_commit_seq: sb.commit_seq, base_page_generation: page_gen }
}
fn frame(seq: u64, pid: u64, fill: u8) -> WalCommitFrame {
    let p = Page { id: PageId(pid), kind: PageKind::Leaf, commit_seq: CommitSeq(seq), payload: vec![fill; 16] };
    WalCommitFrame {
        commit_seq: CommitSeq(seq), directory_root: PageId(pid), page_count: pid,
        feature_flags: FEATURE_ROW_PLACEMENT, pages: vec![(PageId(pid), encode_page(4096, &p).unwrap())],
    }
}
fn raw_page(pid: u64, seq: u64, fill: u8) -> (PageId, Vec<u8>) {
    let p = Page { id: PageId(pid), kind: PageKind::Leaf, commit_seq: CommitSeq(seq), payload: vec![fill; 16] };
    (PageId(pid), encode_page(4096, &p).unwrap())
}

#[test]
fn header_and_multi_commit_replay() {
    let (vfs, sb, path) = (Arc::new(MemVfs::new()), sample_sb(), Path::new("/multi.wal"));
    let mut wal = MicroWal::create(vfs.clone(), path, sample_hdr(&sb, 3), SyncMode::Full).unwrap();
    for s in 2..=4u64 { wal.append_commit(&frame(s, s - 1, s as u8)).unwrap(); }
    assert_eq!((wal.frames_written(), wal.last_commit_seq()), (3, CommitSeq(4)));
    drop(wal);
    let (wal2, report) = MicroWal::open(vfs, path, &sb, 3, SyncMode::Full).unwrap();
    assert!(!report.truncated_tail);
    assert_eq!(report.frames.iter().map(|f| f.commit_seq.0).collect::<Vec<_>>(), vec![2, 3, 4]);
    assert_eq!(wal2.write_offset(), report.file_bytes);
}

#[test]
fn torn_mid_frame_tail_recovery_and_truncate() {
    let (vfs, sb, path) = (Arc::new(MemVfs::new()), sample_sb(), Path::new("/torn.wal"));
    let mut wal = MicroWal::create(vfs.clone(), path, sample_hdr(&sb, 0), SyncMode::Off).unwrap();
    let end1 = wal.append_commit(&frame(2, 1, 0xAA)).unwrap();
    let end2 = wal.append_commit(&frame(3, 2, 0xBB)).unwrap();
    drop(wal);
    vfs.open(path, OpenMode::ReadWrite).unwrap().set_len(end1 + (end2 - end1) / 2).unwrap();
    let (wal2, report) = MicroWal::open(vfs.clone(), path, &sb, 0, SyncMode::Off).unwrap();
    assert!(report.truncated_tail && report.frames.len() == 1 && report.frames[0].commit_seq == CommitSeq(2));
    assert_eq!((report.valid_bytes, wal2.write_offset(), vfs.read_bytes(path).unwrap().len() as u64), (end1, end1, end1));
}

#[test]
fn bit_flip_crc32c_rejected() {
    let (vfs, sb, path) = (Arc::new(MemVfs::new()), sample_sb(), Path::new("/flip.wal"));
    let mut wal = MicroWal::create(vfs.clone(), path, sample_hdr(&sb, 0), SyncMode::Off).unwrap();
    let end1 = wal.append_commit(&frame(2, 1, 0x11)).unwrap();
    wal.append_commit(&frame(3, 2, 0x22)).unwrap();
    drop(wal);
    let mut bytes = vfs.read_bytes(path).unwrap();
    bytes[end1 as usize + 60] ^= 0x01;
    vfs.open(path, OpenMode::ReadWrite).unwrap().write_all_at(0, &bytes).unwrap();
    let (_, report) = MicroWal::open(vfs, path, &sb, 0, SyncMode::Off).unwrap();
    assert!(report.truncated_tail && report.frames.len() == 1);
    assert!(report.stop_reason.unwrap().contains("CRC32C mismatch"));
}

#[test]
fn wrong_uuid_and_stale_generation_rejected() {
    let (vfs, sb, path) = (Arc::new(MemVfs::new()), sample_sb(), Path::new("/id.wal"));
    MicroWal::create(vfs.clone(), path, sample_hdr(&sb, 5), SyncMode::Off).unwrap();
    let mut wrong_uuid = sb; wrong_uuid.db_uuid = DatabaseUuid([0x99; 16]);
    assert!(MicroWal::open(vfs.clone(), path, &wrong_uuid, 5, SyncMode::Off).err().unwrap().message.contains("db_uuid"));
    assert!(MicroWal::open(vfs, path, &sb, 6, SyncMode::Off).err().unwrap().message.contains("page_generation"));
}

#[test]
fn non_monotonic_commit_seq_rejected() {
    let (vfs, sb, path) = (Arc::new(MemVfs::new()), sample_sb(), Path::new("/mono.wal"));
    let mut wal = MicroWal::create(vfs.clone(), path, sample_hdr(&sb, 0), SyncMode::Off).unwrap();
    wal.append_commit(&frame(5, 1, 1)).unwrap();
    assert!(wal.append_commit(&frame(5, 1, 1)).is_err());
    let bad = frame(4, 1, 2).encode(4096).unwrap();
    wal.file.as_ref().unwrap().write_all_at(wal.write_offset, &bad).unwrap();
    drop(wal);
    let (_, report) = MicroWal::open(vfs, path, &sb, 0, SyncMode::Off).unwrap();
    assert!(report.truncated_tail && report.frames.len() == 1);
    assert!(report.stop_reason.unwrap().contains("non-monotonic"));
}

#[test]
fn checkpoint_folds_frames_into_container_and_resets_wal() {
    let (mem, db_path, wal_path) = (Arc::new(MemVfs::new()), Path::new("/ckpt.pga"), Path::new("/ckpt.pga.wal"));
    let c = Container::create_with(mem.clone(), db_path, &CreateOptions { page_size: 4096, sync: SyncMode::Full, ..Default::default() }).unwrap();
    let (base_sb, scratch) = (c.superblock(), Arc::new(MemVfs::new()));
    let sc = Container::create_with(scratch, Path::new("/s.pga"), &CreateOptions { page_size: 4096, sync: SyncMode::Off, ..Default::default() }).unwrap();
    let mut w = sc.begin_write().unwrap();
    let dir = w.put(w.directory_root(), b"wal_key", b"wal_val").unwrap().root;
    w.set_directory_root(dir);
    let next_seq = w.commit().unwrap();
    let sc_sb = sc.superblock();
    let pages = (1..=sc_sb.page_count).map(|pid| (PageId(pid), sc.inner.current().pager.read_raw(PageId(pid)).unwrap())).collect();
    let mut wal = MicroWal::create(mem.clone(), wal_path, sample_hdr(&base_sb, 0), SyncMode::Full).unwrap();
    wal.append_commit(&WalCommitFrame {
        commit_seq: next_seq, directory_root: sc_sb.directory_root,
        page_count: sc_sb.page_count, feature_flags: sc_sb.feature_flags, pages,
    }).unwrap();
    assert_eq!(wal.checkpoint_into(&c, 0).unwrap(), Some(next_seq));
    assert_eq!((c.commit_seq(), wal.write_offset(), wal.header().base_commit_seq), (next_seq, WAL_HEADER_LEN as u64, next_seq));
    assert_eq!(c.snapshot().directory().get(b"wal_key").unwrap(), Some(b"wal_val".to_vec()));
    c.close().unwrap();
    let reopened = Container::open_with(mem, db_path, &OpenOptions { read_only: true, ..Default::default() }).unwrap();
    assert_eq!(reopened.snapshot().directory().get(b"wal_key").unwrap(), Some(b"wal_val".to_vec()));
}

#[test]
fn durable_commit_sync_count_one_flush_wal_vs_two_flush_cow() {
    let wal_vfs = Arc::new(CountingVfs::new(MemVfs::new()));
    let sb = sample_sb();
    let mut wal = MicroWal::create(wal_vfs.clone(), Path::new("/bench.wal"), sample_hdr(&sb, 0), SyncMode::Full).unwrap();
    wal_vfs.writes.store(0, Ordering::Relaxed);
    wal_vfs.syncs.store(0, Ordering::Relaxed);
    for s in 2..=11u64 { wal.append_commit(&frame(s, 1, s as u8)).unwrap(); }
    assert_eq!((wal_vfs.writes.load(Ordering::Relaxed), wal_vfs.syncs.load(Ordering::Relaxed)), (10, 10));
    let cow_vfs = Arc::new(CountingVfs::new(MemVfs::new()));
    let c = Container::create_with(cow_vfs.clone(), Path::new("/bench.pga"), &CreateOptions { page_size: 4096, sync: SyncMode::Full, ..Default::default() }).unwrap();
    cow_vfs.writes.store(0, Ordering::Relaxed);
    cow_vfs.syncs.store(0, Ordering::Relaxed);
    for i in 0..10u32 {
        let mut w = c.begin_write().unwrap();
        let d = w.put(w.directory_root(), format!("k{i}").as_bytes(), b"v").unwrap().root;
        w.set_directory_root(d); w.commit().unwrap();
    }
    assert_eq!(cow_vfs.syncs.load(Ordering::Relaxed), 20, "2 flushes (sync_barrier + sync_data) per CoW commit");
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn os_single_client_durable_commit_timing_note() {
    let dir = tempfile::tempdir().unwrap();
    let (db_path, wal_path) = (dir.path().join("timing.pga"), dir.path().join("timing.pga.wal"));
    let c = Container::create(&db_path, &CreateOptions { page_size: 4096, sync: SyncMode::Full, ..Default::default() }).unwrap();
    let mut wal = MicroWal::create(Arc::new(crate::io::OsVfs), &wal_path, sample_hdr(&c.superblock(), 0), SyncMode::Full).unwrap();
    let n = 10u64;
    let t_wal = std::time::Instant::now();
    for s in 2..=1 + n { wal.append_commit(&frame(s, 1, s as u8)).unwrap(); }
    let wal_ms = t_wal.elapsed().as_secs_f64() * 1000.0;
    let t_cow = std::time::Instant::now();
    for i in 0..n {
        let mut w = c.begin_write().unwrap();
        let d = w.put(w.directory_root(), format!("k{i}").as_bytes(), b"v").unwrap().root;
        w.set_directory_root(d); w.commit().unwrap();
    }
    let cow_ms = t_cow.elapsed().as_secs_f64() * 1000.0;
    // Disclosure: both runs used SyncMode::Full (OsFile::sync_data -> fdatasync/F_FULLFSYNC).
    eprintln!("micro-WAL timing (SyncMode::Full, n={n}): WAL 1-flush={wal_ms:.2}ms, CoW 2-flush={cow_ms:.2}ms");
    assert_eq!(wal.frames_written(), n);
}

#[test]
fn checkpoint_rejects_in_place_overwrite_and_shrinking_page_count() {
    let (mem, db_path, wal_path) = (Arc::new(MemVfs::new()), Path::new("/cow.pga"), Path::new("/cow.pga.wal"));
    let c = Container::create_with(mem.clone(), db_path, &CreateOptions { page_size: 4096, sync: SyncMode::Off, ..Default::default() }).unwrap();
    let mut w = c.begin_write().unwrap();
    let dir = w.put(w.directory_root(), b"k", b"v").unwrap().root;
    w.set_directory_root(dir);
    let seq1 = w.commit().unwrap();
    let base_sb = c.superblock();
    assert!(base_sb.page_count >= 1);

    // Overwriting an existing page id (<= sb.page_count) must be rejected before write_pages.
    let mut wal = MicroWal::create(mem.clone(), wal_path, sample_hdr(&base_sb, 1), SyncMode::Off).unwrap();
    let p = Page { id: PageId(1), kind: PageKind::Leaf, commit_seq: CommitSeq(seq1.0 + 1), payload: vec![0xAA; 16] };
    wal.append_commit(&WalCommitFrame {
        commit_seq: CommitSeq(seq1.0 + 1), directory_root: PageId(1), page_count: base_sb.page_count + 1,
        feature_flags: base_sb.feature_flags, pages: vec![(PageId(1), encode_page(4096, &p).unwrap())],
    }).unwrap();
    let err = wal.checkpoint_into(&c, 1).unwrap_err();
    assert!(err.message.contains("overwrites existing page id 1"), "err={}", err.message);
    assert_eq!(c.commit_seq(), seq1);

    // Shrinking page_count must also be rejected.
    wal.reset(seq1, 1).unwrap();
    let shrink_pc = base_sb.page_count - 1;
    wal.append_commit(&WalCommitFrame {
        commit_seq: CommitSeq(seq1.0 + 1), directory_root: PageId(shrink_pc), page_count: shrink_pc,
        feature_flags: base_sb.feature_flags, pages: vec![],
    }).unwrap();
    let err = wal.checkpoint_into(&c, 1).unwrap_err();
    assert!(err.message.contains("shrinks page_count"), "err={}", err.message);
    assert_eq!(c.commit_seq(), seq1);
}

#[test]
fn oversized_frame_header_rejected_without_allocation() {
    let (vfs, sb, path) = (Arc::new(MemVfs::new()), sample_sb(), Path::new("/huge.wal"));
    let wal = MicroWal::create(vfs.clone(), path, sample_hdr(&sb, 0), SyncMode::Off).unwrap();
    let entry_count = (MAX_WAL_FRAME_BYTES / (ENTRY_ID_LEN as u64 + 4096)) as u32 + 1;
    let payload_len = entry_count as u64 * (ENTRY_ID_LEN as u64 + 4096);
    let mut fhdr = [0u8; WAL_FRAME_HEADER_LEN];
    fhdr[0..4].copy_from_slice(&WAL_FRAME_MAGIC);
    fhdr[4..8].copy_from_slice(&entry_count.to_le_bytes());
    fhdr[8..16].copy_from_slice(&2u64.to_le_bytes());
    fhdr[16..24].copy_from_slice(&1u64.to_le_bytes());
    fhdr[24..32].copy_from_slice(&1u64.to_le_bytes());
    fhdr[40..48].copy_from_slice(&payload_len.to_le_bytes());
    wal.file.as_ref().unwrap().write_all_at(WAL_HEADER_LEN as u64, &fhdr).unwrap();
    drop(wal);
    let (_, report) = MicroWal::open(vfs, path, &sb, 0, SyncMode::Off).unwrap();
    assert!(report.truncated_tail && report.frames.is_empty());
    assert!(report.stop_reason.unwrap().contains("MAX_WAL_FRAME_BYTES"));
}

#[test]
fn encode_and_append_enforce_max_wal_frame_bytes() {
    let (vfs, sb, path) = (Arc::new(MemVfs::new()), sample_sb(), Path::new("/enc_huge.wal"));
    let wal = MicroWal::create(vfs, path, sample_hdr(&sb, 0), SyncMode::Off).unwrap();
    let page_size = 65_536u32;
    let entry_count = (MAX_WAL_FRAME_BYTES / (ENTRY_ID_LEN as u64 + page_size as u64)) as usize + 1;
    let pages = (1..=entry_count).map(|i| (PageId(i as u64), Vec::new())).collect();
    let huge = WalCommitFrame {
        commit_seq: CommitSeq(2),
        directory_root: PageId(1),
        page_count: entry_count as u64,
        feature_flags: FEATURE_ROW_PLACEMENT,
        pages,
    };
    let err = huge.encode(page_size).unwrap_err();
    assert!(err.message.contains("MAX_WAL_FRAME_BYTES"), "err={}", err.message);
    let mut wal_64k = MicroWal::create(
        Arc::new(MemVfs::new()),
        Path::new("/enc_huge64.wal"),
        WalHeader { page_size, ..sample_hdr(&sb, 0) },
        SyncMode::Off,
    ).unwrap();
    assert!(wal_64k.append_commit(&huge).unwrap_err().message.contains("MAX_WAL_FRAME_BYTES"));
    assert_eq!(wal.frames_written(), 0);
}

#[test]
fn reset_is_atomic_and_poisons_on_post_rename_sync_dir_failure() {
    let mem = MemVfs::new();
    let vfs = Arc::new(CountingVfs::new(mem.clone()));
    let sb = sample_sb();
    let path = Path::new("/atomic.wal");
    let mut wal = MicroWal::create(vfs.clone(), path, sample_hdr(&sb, 1), SyncMode::Full).unwrap();
    wal.append_commit(&frame(2, 1, 0xCC)).unwrap();
    let before_bytes = mem.read_bytes(path).unwrap();

    // Pre-rename failure leaves the original WAL intact, removes .tmp, and stays healthy.
    vfs.fail_rename.store(true, Ordering::Relaxed);
    assert!(wal.reset(CommitSeq(2), 1).is_err());
    assert!(!wal.is_poisoned());
    assert_eq!(mem.read_bytes(path).unwrap(), before_bytes);
    assert!(!mem.exists(&sibling_path(path, ".tmp")).unwrap());
    vfs.fail_rename.store(false, Ordering::Relaxed);

    // Successful atomic reset writes .tmp, syncs, renames, syncs dir, and accepts new appends.
    let dir_syncs_before = vfs.dir_syncs.load(Ordering::Relaxed);
    wal.reset(CommitSeq(2), 1).unwrap();
    assert!(vfs.dir_syncs.load(Ordering::Relaxed) > dir_syncs_before);
    assert!(!mem.exists(&sibling_path(path, ".tmp")).unwrap());
    assert_eq!(mem.read_bytes(path).unwrap().len(), WAL_HEADER_LEN);
    wal.append_commit(&frame(3, 1, 0xDD)).unwrap();
    assert_eq!(wal.frames_written(), 1);

    // Post-rename sync_dir failure poisons the in-memory handle while leaving a valid WAL on disk.
    vfs.fail_sync_dir.store(true, Ordering::Relaxed);
    assert!(wal.reset(CommitSeq(3), 1).is_err());
    assert!(wal.is_poisoned());
    assert!(wal.append_commit(&frame(4, 1, 0xEE)).unwrap_err().message.contains("poisoned"));
    vfs.fail_sync_dir.store(false, Ordering::Relaxed);
    let mut sb3 = sb;
    sb3.commit_seq = CommitSeq(3);
    let (_reopened, report) = MicroWal::open(Arc::new(mem), path, &sb3, 1, SyncMode::Full).unwrap();
    assert!(!report.truncated_tail && report.frames.is_empty());
}

#[test]
fn checkpoint_rejects_intra_wal_duplicate_and_invalid_directory_root() {
    let (mem, db_path, wal_path) = (Arc::new(MemVfs::new()), Path::new("/dup_ckpt.pga"), Path::new("/dup_ckpt.pga.wal"));
    let c = Container::create_with(mem.clone(), db_path, &CreateOptions { page_size: 4096, sync: SyncMode::Off, ..Default::default() }).unwrap();
    let base_sb = c.superblock();
    let new_pid = base_sb.page_count + 1;

    // Intra-WAL duplicate PageId across two frames.
    let mut wal = MicroWal::create(mem.clone(), wal_path, sample_hdr(&base_sb, 0), SyncMode::Off).unwrap();
    wal.append_commit(&WalCommitFrame {
        commit_seq: CommitSeq(base_sb.commit_seq.0 + 1), directory_root: PageId(new_pid),
        page_count: new_pid, feature_flags: base_sb.feature_flags, pages: vec![raw_page(new_pid, 2, 1)],
    }).unwrap();
    wal.append_commit(&WalCommitFrame {
        commit_seq: CommitSeq(base_sb.commit_seq.0 + 2), directory_root: PageId(new_pid),
        page_count: new_pid, feature_flags: base_sb.feature_flags, pages: vec![raw_page(new_pid, 3, 2)],
    }).unwrap();
    let err = wal.checkpoint_into(&c, 0).unwrap_err();
    assert!(err.message.contains("duplicates page id"), "err={}", err.message);

    // Empty (NONE) directory_root.
    wal.reset(base_sb.commit_seq, 0).unwrap();
    wal.append_commit(&WalCommitFrame {
        commit_seq: CommitSeq(base_sb.commit_seq.0 + 1), directory_root: PageId::NONE,
        page_count: new_pid, feature_flags: base_sb.feature_flags, pages: vec![raw_page(new_pid, 2, 1)],
    }).unwrap();
    let err = wal.checkpoint_into(&c, 0).unwrap_err();
    assert!(err.message.contains("directory_root"), "err={}", err.message);

    // Dangling directory_root (> sb.page_count and not in folded pages).
    wal.reset(base_sb.commit_seq, 0).unwrap();
    let missing_pid = new_pid + 1;
    wal.append_commit(&WalCommitFrame {
        commit_seq: CommitSeq(base_sb.commit_seq.0 + 1), directory_root: PageId(missing_pid),
        page_count: missing_pid, feature_flags: base_sb.feature_flags, pages: vec![raw_page(new_pid, 2, 1)],
    }).unwrap();
    let err = wal.checkpoint_into(&c, 0).unwrap_err();
    assert!(err.message.contains("directory_root"), "err={}", err.message);
}

#[test]
fn duplicate_page_id_in_same_frame_and_encrypted_wal_rejected() {
    let sb = sample_sb();
    let dup = WalCommitFrame {
        commit_seq: CommitSeq(2),
        directory_root: PageId(1),
        page_count: 1,
        feature_flags: FEATURE_ROW_PLACEMENT,
        pages: vec![raw_page(1, 2, 0xAA), raw_page(1, 2, 0xBB)],
    };
    assert!(dup.encode(4096).unwrap_err().message.contains("duplicate page id 1"));

    // Hand-craft a valid-CRC frame with duplicate PageId to test read_valid_frames rejection.
    let (vfs, path) = (Arc::new(MemVfs::new()), Path::new("/dup_frame.wal"));
    let wal = MicroWal::create(vfs.clone(), path, sample_hdr(&sb, 0), SyncMode::Off).unwrap();
    let payload_len = 2u64 * (ENTRY_ID_LEN as u64 + 4096);
    let mut raw = Vec::new();
    raw.extend_from_slice(&WAL_FRAME_MAGIC);
    raw.extend_from_slice(&2u32.to_le_bytes());
    raw.extend_from_slice(&2u64.to_le_bytes());
    raw.extend_from_slice(&1u64.to_le_bytes());
    raw.extend_from_slice(&1u64.to_le_bytes());
    raw.extend_from_slice(&FEATURE_ROW_PLACEMENT.to_le_bytes());
    raw.extend_from_slice(&payload_len.to_le_bytes());
    for (id, img) in [raw_page(1, 2, 1), raw_page(1, 2, 2)] {
        raw.extend_from_slice(&id.0.to_le_bytes());
        raw.extend_from_slice(&img);
    }
    let crc = crc32c::crc32c(&raw);
    raw.extend_from_slice(&crc.to_le_bytes());
    wal.file.as_ref().unwrap().write_all_at(WAL_HEADER_LEN as u64, &raw).unwrap();
    drop(wal);
    let (_, report) = MicroWal::open(vfs.clone(), path, &sb, 0, SyncMode::Off).unwrap();
    assert!(report.truncated_tail && report.frames.is_empty());
    assert!(report.stop_reason.unwrap().contains("duplicate page id 1"));

    // Encrypted containers and EncryptedVfs must be rejected with 0A000.
    let enc_frame = WalCommitFrame {
        commit_seq: CommitSeq(2), directory_root: PageId(1), page_count: 1,
        feature_flags: FEATURE_ROW_PLACEMENT | FEATURE_ENCRYPTED_PAGES, pages: vec![raw_page(1, 2, 1)],
    };
    assert_eq!(enc_frame.encode(4096).unwrap_err().sqlstate.code(), "0A000");

    let enc_vfs = Arc::new(EncryptedVfs::new(MemVfs::new(), EncryptionKey::from_raw([0x33; 32])));
    assert_eq!(MicroWal::create(enc_vfs.clone(), Path::new("/e.wal"), sample_hdr(&sb, 0), SyncMode::Off).err().unwrap().sqlstate.code(), "0A000");
    let mut enc_sb = sb;
    enc_sb.feature_flags |= FEATURE_ENCRYPTED_PAGES;
    assert_eq!(MicroWal::open(vfs.clone(), path, &enc_sb, 0, SyncMode::Off).err().unwrap().sqlstate.code(), "0A000");

    let enc_c = Container::create_with(enc_vfs, Path::new("/e.pga"), &CreateOptions { page_size: 4096, sync: SyncMode::Off, ..Default::default() }).unwrap();
    let mut plain_wal = MicroWal::create(vfs, Path::new("/p.wal"), sample_hdr(&enc_c.superblock(), 0), SyncMode::Off).unwrap();
    assert_eq!(plain_wal.checkpoint_into(&enc_c, 0).unwrap_err().sqlstate.code(), "0A000");
}

#[test]
fn checkpoint_rejects_missing_trailing_page_for_page_count() {
    let (mem, db_path, wal_path) = (Arc::new(MemVfs::new()), Path::new("/gap.pga"), Path::new("/gap.pga.wal"));
    let c = Container::create_with(mem.clone(), db_path, &CreateOptions { page_size: 4096, sync: SyncMode::Off, ..Default::default() }).unwrap();
    let mut w = c.begin_write().unwrap();
    let dir = w.put(w.directory_root(), b"k", b"v").unwrap().root;
    w.set_directory_root(dir);
    let seq1 = w.commit().unwrap();
    let base_sb = c.superblock();

    // Empty folded set claiming page_count > base.page_count must fail closed before writing superblock.
    let mut wal = MicroWal::create(mem.clone(), wal_path, sample_hdr(&base_sb, 0), SyncMode::Off).unwrap();
    wal.append_commit(&WalCommitFrame {
        commit_seq: CommitSeq(seq1.0 + 1), directory_root: base_sb.directory_root,
        page_count: base_sb.page_count + 2, feature_flags: base_sb.feature_flags, pages: vec![],
    }).unwrap();
    let err = wal.checkpoint_into(&c, 0).unwrap_err();
    assert!(err.message.contains("missing trailing page"), "err={}", err.message);
    assert_eq!(c.commit_seq(), seq1);

    // Sparse folded set missing page_id == last.page_count must also fail closed.
    wal.reset(seq1, 0).unwrap();
    let new_pid = base_sb.page_count + 1;
    wal.append_commit(&WalCommitFrame {
        commit_seq: CommitSeq(seq1.0 + 1), directory_root: PageId(new_pid),
        page_count: new_pid + 1, feature_flags: base_sb.feature_flags, pages: vec![raw_page(new_pid, seq1.0 + 1, 7)],
    }).unwrap();
    let err = wal.checkpoint_into(&c, 0).unwrap_err();
    assert!(err.message.contains("missing trailing page"), "err={}", err.message);
    assert_eq!(c.commit_seq(), seq1);
}

#[test]
fn container_micro_wal_sync_count_10_vs_20_and_fallback() {
    let wal_vfs = Arc::new(CountingVfs::new(MemVfs::new()));
    let c_wal = Container::create_with(
        wal_vfs.clone(), Path::new("/c_wal.pga"),
        &CreateOptions { page_size: 4096, sync: SyncMode::Full, micro_wal: true, ..Default::default() },
    ).unwrap();
    wal_vfs.writes.store(0, Ordering::Relaxed);
    wal_vfs.syncs.store(0, Ordering::Relaxed);
    for i in 0..10u32 {
        let mut w = c_wal.begin_write().unwrap();
        let d = w.put(w.directory_root(), format!("k{i}").as_bytes(), b"v").unwrap().root;
        w.set_directory_root(d); w.commit().unwrap();
    }
    assert_eq!(wal_vfs.syncs.load(Ordering::Relaxed), 10, "micro-WAL commits must use 1 sync_data each");
    assert_eq!(wal_vfs.writes.load(Ordering::Relaxed), 10, "micro-WAL commits must use 1 contiguous write each");
    assert!(c_wal.has_pending_durable());

    // Mixed commit_deferred sets unlogged_deferred, forcing next commit() onto CoW fallback + WAL reset.
    let mut wd = c_wal.begin_write().unwrap();
    let dd = wd.put(wd.directory_root(), b"def", b"v").unwrap().root;
    wd.set_directory_root(dd); wd.commit_deferred().unwrap();
    assert!(c_wal.inner.unlogged_deferred.load(Ordering::Acquire));
    wal_vfs.syncs.store(0, Ordering::Relaxed);
    let mut wc = c_wal.begin_write().unwrap();
    let dc = wc.put(wc.directory_root(), b"sync_after_def", b"v").unwrap().root;
    wc.set_directory_root(dc); wc.commit().unwrap();
    assert!(!c_wal.inner.unlogged_deferred.load(Ordering::Acquire));
    assert!(!c_wal.has_pending_durable());
    assert!(wal_vfs.syncs.load(Ordering::Relaxed) >= 2, "CoW fallback must flush + sync");

    // Subsequent commit returns to the 1-flush WAL fast path.
    wal_vfs.syncs.store(0, Ordering::Relaxed);
    let mut wn = c_wal.begin_write().unwrap();
    let dn = wn.put(wn.directory_root(), b"wal_again", b"v").unwrap().root;
    wn.set_directory_root(dn); wn.commit().unwrap();
    assert_eq!(wal_vfs.syncs.load(Ordering::Relaxed), 1);

    let cow_vfs = Arc::new(CountingVfs::new(MemVfs::new()));
    let c_cow = Container::create_with(
        cow_vfs.clone(), Path::new("/c_cow.pga"),
        &CreateOptions { page_size: 4096, sync: SyncMode::Full, micro_wal: false, ..Default::default() },
    ).unwrap();
    cow_vfs.syncs.store(0, Ordering::Relaxed);
    for i in 0..10u32 {
        let mut w = c_cow.begin_write().unwrap();
        let d = w.put(w.directory_root(), format!("k{i}").as_bytes(), b"v").unwrap().root;
        w.set_directory_root(d); w.commit().unwrap();
    }
    assert_eq!(cow_vfs.syncs.load(Ordering::Relaxed), 20, "CoW commits must use 2 syncs each");
}

#[test]
fn stale_temp_cleanup_and_reidentify_rejects_wal() {
    let mem = Arc::new(MemVfs::new());
    let path = Path::new("/clean.pga");
    let c = Container::create_with(
        mem.clone(), path,
        &CreateOptions { page_size: 4096, sync: SyncMode::Off, micro_wal: false, ..Default::default() },
    ).unwrap();
    c.close().unwrap();
    let wal_tmp = wal_tmp_path_for(path);
    let reid_tmp = sibling_path(path, crate::container::recovery::REIDENTIFY_TEMP_SUFFIX);
    mem.write_bytes(&wal_tmp, vec![1, 2, 3]);
    mem.write_bytes(&reid_tmp, vec![4, 5, 6]);
    let reopened = Container::open_with(mem.clone(), path, &OpenOptions { sync: SyncMode::Off, ..Default::default() }).unwrap();
    assert!(!mem.exists(&wal_tmp).unwrap());
    assert!(!mem.exists(&reid_tmp).unwrap());
    reopened.close().unwrap();

    // reidentify() must refuse with 55000 if <path>.wal exists.
    let wal_path = wal_path_for(path);
    mem.write_bytes(&wal_path, vec![0; WAL_HEADER_LEN]);
    let err = crate::container::recovery::reidentify(mem.as_ref(), path, DatabaseUuid([0x77; 16]), SyncMode::Off).unwrap_err();
    assert_eq!(err.sqlstate.code(), "55000");

    // Encrypted Container::create_with with micro_wal=true fails closed with 0A000 before creating file.
    let enc_vfs = Arc::new(EncryptedVfs::new(MemVfs::new(), EncryptionKey::from_raw([0x22; 32])));
    let enc_err = Container::create_with(
        enc_vfs.clone(), Path::new("/enc_wal.pga"),
        &CreateOptions { micro_wal: true, ..Default::default() },
    ).unwrap_err();
    assert_eq!(enc_err.sqlstate.code(), "0A000");
    assert!(!enc_vfs.exists(Path::new("/enc_wal.pga")).unwrap());
}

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
