use super::*;
use crate::container::{CreateOptions, OpenOptions, SyncMode};
use crate::format::consts::{FEATURE_ROW_PLACEMENT, PageKind};
use crate::format::page::{Page, encode_page};
use crate::io::{EncryptedVfs, EncryptionKey, LockMode, MemVfs, OpenMode, WalSyncMethod};
use pgarbor_common::KvRead;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

#[derive(Debug, Default)]
struct RingCounters {
    writes: AtomicU64,
    sync_withs: AtomicU64,
    syncs: AtomicU64,
    renames: AtomicU64,
    dir_syncs: AtomicU64,
    fail_write_after: AtomicU64, // 0 = never fail; >0 = fail when writes >= value
    fail_sync: AtomicBool,
    fail_sync_with: AtomicBool,
    last_method: std::sync::Mutex<Option<WalSyncMethod>>,
}

#[derive(Debug)]
struct RingCountFile {
    inner: Box<dyn FileIo>,
    c: Arc<RingCounters>,
}

impl FileIo for RingCountFile {
    fn identity(&self) -> io::Result<(u64, u64)> { self.inner.identity() }
    fn read_at(&self, off: u64, buf: &mut [u8]) -> io::Result<usize> { self.inner.read_at(off, buf) }
    fn write_at(&self, off: u64, buf: &[u8]) -> io::Result<usize> {
        let n = self.c.writes.fetch_add(1, Ordering::Relaxed) + 1;
        let lim = self.c.fail_write_after.load(Ordering::Acquire);
        if lim > 0 && n >= lim {
            return Err(io::Error::from_raw_os_error(5));
        }
        self.inner.write_at(off, buf)
    }
    fn sync_data(&self) -> io::Result<()> {
        self.c.syncs.fetch_add(1, Ordering::Relaxed);
        if self.c.fail_sync.load(Ordering::Acquire) {
            return Err(io::Error::from_raw_os_error(5));
        }
        self.inner.sync_data()
    }
    fn sync_barrier(&self) -> io::Result<()> {
        self.c.syncs.fetch_add(1, Ordering::Relaxed);
        self.inner.sync_barrier()
    }
    fn sync_with(&self, method: WalSyncMethod) -> io::Result<()> {
        self.c.sync_withs.fetch_add(1, Ordering::Relaxed);
        *self.c.last_method.lock().unwrap() = Some(method);
        if self.c.fail_sync.load(Ordering::Acquire) || self.c.fail_sync_with.load(Ordering::Acquire) {
            return Err(io::Error::from_raw_os_error(5));
        }
        self.inner.sync_with(method)
    }
    fn sync_all(&self) -> io::Result<()> { self.inner.sync_all() }
    fn len(&self) -> io::Result<u64> { self.inner.len() }
    fn set_len(&self, len: u64) -> io::Result<()> { self.inner.set_len(len) }
    fn try_lock(&self, mode: LockMode) -> io::Result<()> { self.inner.try_lock(mode) }
    fn unlock(&self) -> io::Result<()> { self.inner.unlock() }
}

#[derive(Debug)]
struct RingCountVfs {
    inner: MemVfs,
    c: Arc<RingCounters>,
}

impl RingCountVfs {
    fn new(inner: MemVfs) -> Self { Self { inner, c: Arc::new(RingCounters::default()) } }
    fn reset_counts(&self) {
        self.c.writes.store(0, Ordering::Relaxed);
        self.c.sync_withs.store(0, Ordering::Relaxed);
        self.c.syncs.store(0, Ordering::Relaxed);
        self.c.renames.store(0, Ordering::Relaxed);
        self.c.dir_syncs.store(0, Ordering::Relaxed);
    }
}

impl Vfs for RingCountVfs {
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Box<dyn FileIo>> {
        Ok(Box::new(RingCountFile { inner: self.inner.open(path, mode)?, c: Arc::clone(&self.c) }))
    }
    fn exists(&self, path: &Path) -> io::Result<bool> { self.inner.exists(path) }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.c.renames.fetch_add(1, Ordering::Relaxed);
        self.inner.rename(from, to)
    }
    fn remove_file(&self, path: &Path) -> io::Result<()> { self.inner.remove_file(path) }
    fn sync_dir(&self, dir: &Path) -> io::Result<()> {
        self.c.dir_syncs.fetch_add(1, Ordering::Relaxed);
        self.inner.sync_dir(dir)
    }
}

fn sample_sb() -> Superblock { Superblock::new_empty(4096, DatabaseUuid([0x99; 16]), 1_700_000_000_000) }
fn sample_hdr(sb: &Superblock, pg: u64) -> WalHeader {
    WalHeader { db_uuid: sb.db_uuid, page_size: sb.page_size, base_commit_seq: sb.commit_seq, base_page_generation: pg }
}
fn raw_page(pid: u64, seq: u64, fill: u8) -> (PageId, Vec<u8>) {
    (PageId(pid), encode_page(4096, &Page { kind: PageKind::Leaf, id: PageId(pid), commit_seq: CommitSeq(seq), payload: vec![fill; 128] }).unwrap())
}
fn commit_frame(seq: u64, pid: u64, fill: u8) -> WalCommitFrame {
    WalCommitFrame { commit_seq: CommitSeq(seq), directory_root: PageId(pid), page_count: pid, feature_flags: FEATURE_ROW_PLACEMENT, pages: vec![raw_page(pid, seq, fill)] }
}

#[test]
fn ring_wrap_around_and_crash_mid_wrap() {
    let mem = MemVfs::new();
    let vfs = Arc::new(RingCountVfs::new(mem.clone()));
    let sb = sample_sb();
    let path = Path::new("/wrap.wal");
    let ring_bytes = 32 * 1024; // 8 x 4 KiB blocks; each 1-page frame is 8 KiB.
    let mut ring = WalRing::create_unchecked_min(
        vfs.clone(), path, sample_hdr(&sb, 0), ring_bytes, SyncMode::Full, WalSyncMethod::FsyncWritethrough,
    ).unwrap();
    assert_eq!(mem.read_bytes(path).unwrap().len() as u64, WAL_V2_RING_OFFSET + ring_bytes);

    // Advance head_offset to 8192 (epoch=2, base_commit_seq=2) so wrap space [0, 8192) is available.
    ring.advance_header(CommitSeq(2), 0, 8192).unwrap();
    assert_eq!(ring.header().wal_epoch, 2);
    assert_eq!(ring.header().head_offset, 8192);

    // Append seq 3 at [8192..16384] and seq 4 at [16384..24576] (both epoch=2).
    ring.append_commit(&commit_frame(3, 1, 0x33)).unwrap();
    ring.append_commit(&commit_frame(4, 2, 0x44)).unwrap();
    assert_eq!(ring.write_cursor(), 24576);
    assert_eq!(ring.active_epoch(), 2);

    // Appending seq 5 (8 KiB) must emit WrapPad(epoch=2) at 24576, bump epoch=3, write seq 5 at 0.
    vfs.reset_counts();
    ring.append_commit(&commit_frame(5, 3, 0x55)).unwrap();
    assert_eq!(vfs.c.writes.load(Ordering::Relaxed), 2, "wrap writes WrapPad then frame");
    assert_eq!(vfs.c.sync_withs.load(Ordering::Relaxed), 1, "wrap uses single sync_with");
    assert_eq!(*vfs.c.last_method.lock().unwrap(), Some(WalSyncMethod::FsyncWritethrough));
    assert_eq!(ring.active_epoch(), 3);
    assert_eq!(ring.write_cursor(), 8192);
    drop(ring);

    // Recover all 3 frames across the wrap boundary via read_valid_frames magic dispatch.
    let mut sb_after_adv = sb;
    sb_after_adv.commit_seq = CommitSeq(2);
    let f = vfs.open(path, OpenMode::ReadOnly).unwrap();
    let rep = read_valid_frames(f.as_ref(), path, &sb_after_adv, 0).unwrap();
    assert!(!rep.truncated_tail);
    let seqs: Vec<u64> = rep.frames.iter().map(|fr| fr.commit_seq.0).collect();
    assert_eq!(seqs, vec![3, 4, 5]);
    let meta = rep.ring_meta.expect("PGAWAL02 must populate ring_meta");
    assert_eq!(meta.format, "PGAWAL02");
    assert_eq!(meta.wal_epoch, 2);
    assert_eq!(meta.ring_capacity, ring_bytes);
    assert_eq!(meta.head_offset, 8192);
    drop(f);

    // Crash mid-wrap: overwrite wrapped frame at ring offset 0 with a stale epoch=1 frame.
    let mut raw = mem.read_bytes(path).unwrap();
    let stale = encode_v2_commit_frame(&commit_frame(5, 3, 0xAA), 4096, 1).unwrap();
    raw[WAL_V2_RING_OFFSET as usize..WAL_V2_RING_OFFSET as usize + stale.len()].copy_from_slice(&stale);
    mem.write_bytes(path, raw);
    let f2 = vfs.open(path, OpenMode::ReadOnly).unwrap();
    let rep2 = read_valid_frames(f2.as_ref(), path, &sb_after_adv, 0).unwrap();
    assert!(rep2.truncated_tail);
    assert_eq!(rep2.frames.iter().map(|fr| fr.commit_seq.0).collect::<Vec<_>>(), vec![3, 4]);
    assert!(rep2.stop_reason.as_deref().unwrap_or("").contains("epoch mismatch"));
}

#[test]
fn ring_torn_4k_frame_and_stale_epoch_rejection() {
    let mem = MemVfs::new();
    let vfs = Arc::new(RingCountVfs::new(mem.clone()));
    let sb = sample_sb();
    let path = Path::new("/torn.wal");
    let ring_bytes = 64 * 1024;
    let mut ring = WalRing::create_unchecked_min(
        vfs.clone(), path, sample_hdr(&sb, 0), ring_bytes, SyncMode::Full, WalSyncMethod::Fdatasync,
    ).unwrap();
    ring.append_commit(&commit_frame(2, 1, 0x22)).unwrap();
    ring.append_commit(&commit_frame(3, 2, 0x33)).unwrap();
    drop(ring);

    // Corrupt a byte inside frame 3 (offset 8192 inside ring).
    let mut raw = mem.read_bytes(path).unwrap();
    raw[(WAL_V2_RING_OFFSET + 8192 + 80) as usize] ^= 0xFF;
    mem.write_bytes(path, raw);

    let (mut ring, rep) = WalRing::open(vfs.clone(), path, &sb, 0, SyncMode::Full, WalSyncMethod::Fdatasync).unwrap();
    assert!(rep.truncated_tail);
    assert_eq!(rep.frames.iter().map(|fr| fr.commit_seq.0).collect::<Vec<_>>(), vec![2]);
    // Ring file size must NOT shrink on torn frame recovery.
    assert_eq!(mem.read_bytes(path).unwrap().len() as u64, WAL_V2_RING_OFFSET + ring_bytes);

    // Zero-rename checkpoint advance bumps epoch and rejects stale frame at offset 0.
    vfs.reset_counts();
    ring.advance_header(CommitSeq(2), 0, 0).unwrap();
    assert_eq!(vfs.c.renames.load(Ordering::Relaxed), 0);
    assert_eq!(vfs.c.dir_syncs.load(Ordering::Relaxed), 0);
    assert_eq!(vfs.c.writes.load(Ordering::Relaxed), 2);
    assert_eq!(vfs.c.sync_withs.load(Ordering::Relaxed), 2);
    drop(ring);

    let mut sb_after_adv = sb;
    sb_after_adv.commit_seq = CommitSeq(2);
    let f = vfs.open(path, OpenMode::ReadOnly).unwrap();
    let after = read_valid_frames(f.as_ref(), path, &sb_after_adv, 0).unwrap();
    assert!(after.frames.is_empty(), "stale epoch=1 frame at offset 0 must not replay under epoch=2");
    assert!(!after.truncated_tail, "stale prior-epoch frame at head_offset is a clean ring end");
    assert!(after.stop_reason.is_none());
    drop(f);

    // Future-epoch frame (epoch=99 > 2) or zero-epoch frame (0) at head_offset must still report corruption.
    let mut raw = mem.read_bytes(path).unwrap();
    let future = encode_v2_commit_frame(&commit_frame(3, 1, 0x77), 4096, 99).unwrap();
    raw[WAL_V2_RING_OFFSET as usize..WAL_V2_RING_OFFSET as usize + future.len()].copy_from_slice(&future);
    mem.write_bytes(path, raw.clone());
    let f_fut = vfs.open(path, OpenMode::ReadOnly).unwrap();
    let rep_fut = read_valid_frames(f_fut.as_ref(), path, &sb_after_adv, 0).unwrap();
    assert!(rep_fut.frames.is_empty());
    assert!(rep_fut.truncated_tail);
    assert!(rep_fut.stop_reason.as_deref().unwrap_or("").contains("epoch mismatch"));
    drop(f_fut);

    let zero_ep = encode_v2_commit_frame(&commit_frame(3, 1, 0x88), 4096, 0).unwrap();
    raw[WAL_V2_RING_OFFSET as usize..WAL_V2_RING_OFFSET as usize + zero_ep.len()].copy_from_slice(&zero_ep);
    mem.write_bytes(path, raw);
    let f_zero = vfs.open(path, OpenMode::ReadOnly).unwrap();
    let rep_zero = read_valid_frames(f_zero.as_ref(), path, &sb_after_adv, 0).unwrap();
    assert!(rep_zero.frames.is_empty());
    assert!(rep_zero.truncated_tail);
    assert!(rep_zero.stop_reason.as_deref().unwrap_or("").contains("epoch mismatch"));
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn ring_zero_rename_checkpoint_preserves_inode() {
    use std::os::unix::fs::MetadataExt;
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("ino.pga");
    let wal_path = wal_path_for(&db_path);
    let c = Container::create(
        &db_path,
        &CreateOptions {
            page_size: 4096, sync: SyncMode::Full, micro_wal: true,
            wal_sync_method: WalSyncMethod::Fsync,
            wal_ring_bytes: WAL_V2_MIN_RING_BYTES,
            ..Default::default()
        },
    ).unwrap();
    let ino_before = std::fs::metadata(&wal_path).unwrap().ino();
    for i in 0..5u32 {
        let mut w = c.begin_write().unwrap();
        let d = w.put(w.directory_root(), format!("k{i}").as_bytes(), b"v").unwrap().root;
        w.set_directory_root(d);
        w.commit().unwrap();
    }
    assert_eq!(c.wal_ring_meta().unwrap().format, "PGAWAL02");
    assert_eq!(c.wal_ring_meta().unwrap().wal_epoch, 1);
    // Durable flush triggers zero-rename header slot advance (epoch bumps, inode unchanged!).
    c.flush_durable().unwrap();
    let ino_after = std::fs::metadata(&wal_path).unwrap().ino();
    assert_eq!(ino_before, ino_after, "PGAWAL02 checkpoint advance must NOT rename/replace file");
    assert_eq!(c.wal_ring_meta().unwrap().wal_epoch, 2);
    c.close().unwrap();
}

#[test]
fn pgawal01_upgrades_to_pgawal02_on_writable_open() {
    let mem = Arc::new(MemVfs::new());
    let db_path = Path::new("/upgrade.pga");
    let wal_path = wal_path_for(db_path);
    let c = Container::create_with(
        mem.clone(), db_path,
        &CreateOptions { page_size: 4096, sync: SyncMode::Off, micro_wal: false, ..Default::default() },
    ).unwrap();
    // Attach a legacy PGAWAL01 sidecar and commit one frame into it.
    let sb = c.superblock();
    let v1 = MicroWal::create(
        mem.clone(), &wal_path,
        WalHeader { db_uuid: sb.db_uuid, page_size: sb.page_size, base_commit_seq: sb.commit_seq, base_page_generation: 0 },
        SyncMode::Off,
    ).unwrap();
    c.attach_wal(v1, 0);
    let mut w = c.begin_write().unwrap();
    let d = w.put(w.directory_root(), b"legacy_k", b"legacy_v").unwrap().root;
    w.set_directory_root(d);
    w.commit().unwrap();
    // Verify read_valid_frames reports ring_meta = None for PGAWAL01.
    let v1_f = mem.open(&wal_path, OpenMode::ReadOnly).unwrap();
    let v1_rep = read_valid_frames(v1_f.as_ref(), &wal_path, &sb, 0).unwrap();
    assert!(v1_rep.ring_meta.is_none());
    assert_eq!(v1_rep.frames.len(), 1);
    drop(v1_f);
    // Crash without flushing durable.
    drop(c);
    assert_eq!(&mem.read_bytes(&wal_path).unwrap()[0..8], &WAL_MAGIC);

    // Writable open with micro_wal=true checkpoints v1, unlinks v1, and creates PGAWAL02 ring.
    let reopened = Container::open_with(
        mem.clone(), db_path,
        &OpenOptions { sync: SyncMode::Off, micro_wal: true, wal_ring_bytes: WAL_V2_MIN_RING_BYTES, ..Default::default() },
    ).unwrap();
    assert_eq!(reopened.snapshot().directory().get(b"legacy_k").unwrap(), Some(b"legacy_v".to_vec()));
    assert_eq!(&mem.read_bytes(&wal_path).unwrap()[0..8], &WAL_V2_MAGIC);
    let meta = reopened.wal_ring_meta().expect("must upgrade to PGAWAL02");
    assert_eq!(meta.format, "PGAWAL02");
    assert_eq!(meta.ring_capacity, WAL_V2_MIN_RING_BYTES);
    reopened.close().unwrap();
}

#[test]
fn wal_group_commit_multithread_and_poison_propagation() {
    let mem = MemVfs::new();
    let vfs = Arc::new(RingCountVfs::new(mem));
    let db_path = Path::new("/grp.pga");
    let wal_path = wal_path_for(db_path);
    let c = Container::create_with(
        vfs.clone(), db_path,
        &CreateOptions { page_size: 4096, sync: SyncMode::Full, micro_wal: true, wal_ring_bytes: WAL_V2_MIN_RING_BYTES, ..Default::default() },
    ).unwrap();
    vfs.reset_counts();

    let n_threads = 8u64;
    // Hold `wal` mutex while thread 0 becomes the leader (pops seq=2 and blocks on `wal`),
    // then enqueue threads 1..8 behind it so they coalesce deterministically into 1 follower batch.
    let wal_hold = c.inner.wal.lock().unwrap();
    let mut handles = Vec::with_capacity(n_threads as usize);
    let c0 = c.clone();
    handles.push(std::thread::spawn(move || {
        let seq = CommitSeq(2);
        let frame = encode_v2_commit_frame(&commit_frame(seq.0, 1, 1), 4096, 1).unwrap();
        WalGroupCommit::submit_for_container(&c0.inner, seq, frame).unwrap()
    }));
    while c.inner.wal_group.state_snapshot() != (true, 0) {
        std::thread::yield_now();
    }
    for i in 1..n_threads {
        let c = c.clone();
        handles.push(std::thread::spawn(move || {
            let seq = CommitSeq(i + 2);
            let frame = encode_v2_commit_frame(&commit_frame(seq.0, i + 1, (i + 1) as u8), 4096, 1).unwrap();
            WalGroupCommit::submit_for_container(&c.inner, seq, frame).unwrap()
        }));
    }
    while c.inner.wal_group.state_snapshot() != (true, (n_threads - 1) as usize) {
        std::thread::yield_now();
    }
    drop(wal_hold);
    for h in handles {
        match h.join().unwrap() {
            GroupCommitOutcome::Appended { durable_seq, .. } => assert!(durable_seq.0 >= 2),
            GroupCommitOutcome::NeedsCheckpoint => panic!("unexpected NeedsCheckpoint on fresh 16 MiB ring"),
        }
    }
    assert_eq!(c.wal_durable_seq(), n_threads + 1);
    let syncs = vfs.c.sync_withs.load(Ordering::Relaxed);
    assert!((1..=2).contains(&syncs), "expected 1..=2 group syncs, got {syncs}");
    assert_eq!(&vfs.inner.read_bytes(&wal_path).unwrap()[0..8], &WAL_V2_MAGIC);

    // Inject sync failure: must poison both WalRing and Container (58030) and wake all waiters.
    vfs.c.fail_sync.store(true, Ordering::Release);
    let f_bad = encode_v2_commit_frame(&commit_frame(n_threads + 2, n_threads + 1, 0xEE), 4096, 1).unwrap();
    let err = WalGroupCommit::submit_for_container(&c.inner, CommitSeq(n_threads + 2), f_bad).unwrap_err();
    assert_eq!(err.sqlstate.code(), "58030");
    assert!(c.is_poisoned());
    assert_eq!(c.begin_write().unwrap_err().sqlstate.code(), "58030");
}

#[test]
fn ring_header_advance_sync_failure_poisons_container() {
    let mem = MemVfs::new();
    let vfs = Arc::new(RingCountVfs::new(mem));
    let db_path = Path::new("/hdr_fail.pga");
    let c = Container::create_with(
        vfs.clone(), db_path,
        &CreateOptions { page_size: 4096, sync: SyncMode::Full, micro_wal: true, wal_ring_bytes: WAL_V2_MIN_RING_BYTES, ..Default::default() },
    ).unwrap();
    let mut w = c.begin_write().unwrap();
    let d = w.put(w.directory_root(), b"k", b"v").unwrap().root;
    w.set_directory_root(d);
    let seq = w.commit().unwrap();
    assert_eq!(seq, CommitSeq(2));
    // Fail the zero-rename header slot sync_with during flush_durable_seq: superblock is durable so Ok(2), container poisoned (58030).
    vfs.c.fail_sync_with.store(true, Ordering::Release);
    let durable = c.inner.flush_durable_seq().expect("post-sync WAL header advance failure must still return Ok(durable_after)");
    assert_eq!(durable, CommitSeq(2));
    assert!(c.is_poisoned());
    assert_eq!(c.begin_write().unwrap_err().sqlstate.code(), "58030");
}

#[test]
fn backup_bump_page_generation_uses_max_across_markers() {
    let mem = Arc::new(MemVfs::new());
    let path = Path::new("/gen_mono.pga");
    let c = Container::create_with(
        mem, path,
        &CreateOptions { page_size: 4096, sync: SyncMode::Off, micro_wal: true, wal_ring_bytes: WAL_V2_MIN_RING_BYTES, ..Default::default() },
    ).unwrap();
    // Seed Mbackup_identity with page_generation=2, and Mpage_generation with higher value 10.
    let _ = crate::backup::bump_page_generation(&c).unwrap();
    let mut w = c.begin_write().unwrap();
    let dir = w.directory_root();
    let new_dir = w.put(dir, b"Mpage_generation", &10u64.to_le_bytes()).unwrap().root;
    w.set_directory_root(new_dir);
    w.set_wal_page_generation(10);
    w.commit().unwrap();

    // A-P0-1b: bump_page_generation must advance from max(Mfile_identity, Mbackup_identity, Mpage_generation) = 10 -> 11.
    let id = crate::backup::bump_page_generation(&c).unwrap();
    assert_eq!(id.page_generation, 11);
    assert_eq!(c.wal_page_generation(), 11);
    assert_eq!(read_directory_page_generation(&c.snapshot()).unwrap(), 11);
}

#[test]
fn validate_ring_bytes_and_encrypted_sync_with() {
    assert!(validate_wal_ring_bytes(WAL_V2_MIN_RING_BYTES).is_ok());
    assert!(validate_wal_ring_bytes(WAL_V2_DEFAULT_RING_BYTES).is_ok());
    assert_eq!(validate_wal_ring_bytes(WAL_V2_MIN_RING_BYTES - 4096).unwrap_err().sqlstate.code(), "22023");
    assert_eq!(validate_wal_ring_bytes(WAL_V2_MIN_RING_BYTES + 1).unwrap_err().sqlstate.code(), "22023");

    // EncryptedFile::sync_with delegates cleanly to inner FileIo::sync_with.
    let inner = RingCountVfs::new(MemVfs::new());
    let enc = EncryptedVfs::new(inner, EncryptionKey::from_raw([0x33; 32]));
    let f = enc.open(Path::new("/e.pga"), OpenMode::CreateNew).unwrap();
    f.sync_with(WalSyncMethod::FsyncWritethrough).unwrap();
    assert_eq!(enc.inner().c.sync_withs.load(Ordering::Relaxed), 1);
    assert_eq!(*enc.inner().c.last_method.lock().unwrap(), Some(WalSyncMethod::FsyncWritethrough));
}

#[test]
fn ring_clean_zeroed_tail_reopen_performs_zero_advance_syncs() {
    let mem = MemVfs::new();
    let vfs = Arc::new(RingCountVfs::new(mem.clone()));
    let db_path = Path::new("/clean_zero.pga");
    let wal_path = wal_path_for(db_path);
    let c = Container::create_with(
        vfs.clone(),
        db_path,
        &CreateOptions {
            page_size: 4096,
            sync: SyncMode::Full,
            micro_wal: true,
            wal_ring_bytes: WAL_V2_MIN_RING_BYTES,
            ..Default::default()
        },
    )
    .unwrap();
    let sb = c.superblock();

    // Fresh ring with all-zero tail must recover cleanly without truncated_tail / stop_reason.
    vfs.reset_counts();
    let (mut ring, rep) = WalRing::open(
        vfs.clone(),
        &wal_path,
        &sb,
        0,
        SyncMode::Full,
        WalSyncMethod::FsyncWritethrough,
    )
    .unwrap();
    assert!(!rep.truncated_tail);
    assert!(rep.stop_reason.is_none());
    assert!(rep.frames.is_empty());

    // checkpoint_into on a clean zeroed-tail ring must do 0 writes and 0 sync_with (no advance_header).
    assert_eq!(ring.checkpoint_into(&c, 0).unwrap(), None);
    assert_eq!(vfs.c.writes.load(Ordering::Relaxed), 0);
    assert_eq!(vfs.c.sync_withs.load(Ordering::Relaxed), 0);
    assert_eq!(ring.header().wal_epoch, 1);
    drop(ring);

    // Non-zero non-magic header must still be flagged as a bad/truncated tail.
    let mut raw = mem.read_bytes(&wal_path).unwrap();
    raw[WAL_V2_RING_OFFSET as usize + 4] = 0x01;
    mem.write_bytes(&wal_path, raw);
    let f = vfs.open(&wal_path, OpenMode::ReadOnly).unwrap();
    let bad = read_valid_frames(f.as_ref(), &wal_path, &sb, 0).unwrap();
    assert!(bad.truncated_tail);
    assert!(bad.stop_reason.as_deref().unwrap_or("").contains("bad PGW2 frame magic"));
}

#[test]
fn ring_recovers_from_slot_b_when_slot_a_magic_is_corrupt() {
    let mem = MemVfs::new();
    let vfs = Arc::new(RingCountVfs::new(mem.clone()));
    let sb = sample_sb();
    let path = Path::new("/slot_b_only.wal");
    let ring_bytes = 64 * 1024;
    let mut ring = WalRing::create_unchecked_min(
        vfs.clone(), path, sample_hdr(&sb, 0), ring_bytes, SyncMode::Full, WalSyncMethod::Fdatasync,
    ).unwrap();
    // Advance header so Slot B holds epoch=2, base_commit_seq=2, head_offset=8192.
    ring.advance_header(CommitSeq(2), 0, 8192).unwrap();
    ring.append_commit(&commit_frame(3, 1, 0x33)).unwrap();
    ring.append_commit(&commit_frame(4, 2, 0x44)).unwrap();
    drop(ring);

    // Corrupt Slot A bytes 0..8 while Slot B remains valid.
    let mut raw = mem.read_bytes(path).unwrap();
    raw[0..8].copy_from_slice(b"CORRUPT!");
    mem.write_bytes(path, raw.clone());

    let mut sb_after_adv = sb;
    sb_after_adv.commit_seq = CommitSeq(2);
    let f = vfs.open(path, OpenMode::ReadOnly).unwrap();
    let meta = peek_wal_ring_meta(f.as_ref(), path).unwrap().expect("must detect PGAWAL02 from Slot B");
    assert_eq!(meta.format, "PGAWAL02");
    assert_eq!(meta.wal_epoch, 2);
    assert_eq!(meta.ring_capacity, ring_bytes);
    assert_eq!(meta.head_offset, 8192);

    let rep = read_valid_frames(f.as_ref(), path, &sb_after_adv, 0).unwrap();
    assert!(!rep.truncated_tail);
    assert_eq!(rep.frames.iter().map(|fr| fr.commit_seq.0).collect::<Vec<_>>(), vec![3, 4]);
    assert_eq!(rep.ring_meta, Some(meta));
    assert_eq!(peek_wal_magic(f.as_ref(), path).unwrap(), WAL_V2_MAGIC);
    drop(f);

    // Corrupting Slot B magic as well must fail both entry points cleanly.
    raw[WAL_V2_SLOT_B_OFFSET as usize..WAL_V2_SLOT_B_OFFSET as usize + 8].copy_from_slice(b"BADSLTB!");
    mem.write_bytes(path, raw);
    let f2 = vfs.open(path, OpenMode::ReadOnly).unwrap();
    assert!(peek_wal_ring_meta(f2.as_ref(), path).is_err());
    assert!(read_valid_frames(f2.as_ref(), path, &sb_after_adv, 0).is_err());
}

#[test]
fn validate_v2_frame_len_and_append_encoded_batch_checks() {
    let valid = encode_v2_commit_frame(&commit_frame(2, 1, 0x22), 4096, 1).unwrap();
    assert!(ring_codec::validate_v2_frame_len(&valid).is_ok());

    let mut bad_magic = valid.clone();
    bad_magic[0..4].copy_from_slice(b"BAD!");
    assert!(ring_codec::validate_v2_frame_len(&bad_magic).unwrap_err().message.contains("bad magic"));

    let mut bad_padded = valid.clone();
    bad_padded[64..72].copy_from_slice(&4096u64.to_le_bytes());
    assert!(ring_codec::validate_v2_frame_len(&bad_padded).unwrap_err().message.contains("padded_len"));

    let oversized = vec![0u8; (MAX_WAL_FRAME_BYTES + WAL_ALIGN) as usize];
    assert!(
        ring_codec::validate_v2_frame_len(&oversized)
            .unwrap_err()
            .message
            .contains("MAX_WAL_FRAME_BYTES")
    );

    let mem = MemVfs::new();
    let vfs = Arc::new(RingCountVfs::new(mem));
    let sb = sample_sb();
    let path = Path::new("/batch_validate.wal");
    let mut ring = WalRing::create_unchecked_min(
        vfs,
        path,
        sample_hdr(&sb, 0),
        64 * 1024,
        SyncMode::Full,
        WalSyncMethod::Fdatasync,
    )
    .unwrap();
    assert!(
        ring.append_encoded_batch(&mut [(CommitSeq(2), bad_magic)])
            .unwrap_err()
            .message
            .contains("bad magic")
    );
    assert!(
        ring.append_encoded_batch(&mut [(CommitSeq(2), bad_padded)])
            .unwrap_err()
            .message
            .contains("padded_len")
    );
    assert!(
        ring.append_encoded_batch(&mut [(CommitSeq(2), oversized)])
            .unwrap_err()
            .message
            .contains("MAX_WAL_FRAME_BYTES")
    );
}

#[test]
fn ring_batch_bufs_shrink_after_oversized_batches() {
    fn raw_pgw2_frame(seq: u64, entry_count: u32) -> Vec<u8> {
        let entry_size = (ENTRY_ID_LEN + 4096) as u64;
        let payload_len = (entry_count as u64) * entry_size;
        let total_len = v2_frame_len_for(4096, entry_count as usize).unwrap() as usize;
        let mut buf = vec![0u8; total_len];
        ring_codec::write_v2_header_fields(
            &mut buf,
            &ring_codec::V2FrameFields {
                frame_kind: WAL_V2_FRAME_COMMIT,
                wal_epoch: 1,
                commit_seq: CommitSeq(seq),
                directory_root: PageId(1),
                page_count: (entry_count as u64).max(1),
                feature_flags: FEATURE_ROW_PLACEMENT,
                entry_count,
                payload_len,
                padded_len: total_len as u64,
            },
        );
        buf
    }

    let mem = MemVfs::new();
    let vfs = Arc::new(RingCountVfs::new(mem));
    let sb = sample_sb();
    let path = Path::new("/batch_shrink.wal");
    // 1277 entries of 4096-byte pages => 5 MiB aligned; 2043 entries => 8 MiB aligned.
    let five_mib_entries = 1277u32;
    let eight_mib_entries = 2043u32;
    assert_eq!(v2_frame_len_for(4096, five_mib_entries as usize), Some(5 * 1024 * 1024));
    assert_eq!(v2_frame_len_for(4096, eight_mib_entries as usize), Some(8 * 1024 * 1024));
    let mut ring = WalRing::create_unchecked_min(
        vfs,
        path,
        sample_hdr(&sb, 0),
        WAL_V2_MIN_RING_BYTES,
        SyncMode::Off,
        WalSyncMethod::Fdatasync,
    )
    .unwrap();

    // Unwrapped oversized batch grows batch_buf1 > 4 MiB, then shrinks back <= 4 MiB.
    let (accepted, res) = ring
        .append_encoded_batch(&mut [(CommitSeq(2), raw_pgw2_frame(2, five_mib_entries))])
        .unwrap();
    assert_eq!(accepted, 1);
    assert!(matches!(res, ring::RingAppendResult::Appended { last_seq: CommitSeq(2), .. }));
    let (c1, c2) = ring.batch_buf_capacities();
    assert!(c1 <= ring::WAL_SCRATCH_RETAIN_BYTES, "batch_buf1 cap {c1} exceeded retain limit");
    assert!(c2 <= ring::WAL_SCRATCH_RETAIN_BYTES, "batch_buf2 cap {c2} exceeded retain limit");

    // Wrapped oversized batch grows batch_buf2 > 4 MiB, then shrinks back <= 4 MiB.
    ring.advance_header(CommitSeq(3), 0, 6 * 1024 * 1024).unwrap();
    let (accepted_fill, _) = ring
        .append_encoded_batch(&mut [(CommitSeq(4), raw_pgw2_frame(4, eight_mib_entries))])
        .unwrap();
    assert_eq!(accepted_fill, 1);
    assert_eq!(ring.write_cursor(), 14 * 1024 * 1024);

    let (accepted_wrap, res_wrap) = ring
        .append_encoded_batch(&mut [(CommitSeq(5), raw_pgw2_frame(5, five_mib_entries))])
        .unwrap();
    assert_eq!(accepted_wrap, 1);
    assert!(matches!(res_wrap, ring::RingAppendResult::Appended { last_seq: CommitSeq(5), .. }));
    let (c1, c2) = ring.batch_buf_capacities();
    assert!(c1 <= ring::WAL_SCRATCH_RETAIN_BYTES, "batch_buf1 cap {c1} exceeded retain limit");
    assert!(c2 <= ring::WAL_SCRATCH_RETAIN_BYTES, "batch_buf2 cap {c2} exceeded retain limit");

    // Oversized frame followed by an invalid frame must still shrink batch_buf1 on early `?` error exit.
    ring.advance_header(CommitSeq(6), 0, 0).unwrap();
    let mut bad_seq = raw_pgw2_frame(7, 0);
    bad_seq[16..24].copy_from_slice(&999u64.to_le_bytes());
    let err = ring
        .append_encoded_batch(&mut [
            (CommitSeq(7), raw_pgw2_frame(7, five_mib_entries)),
            (CommitSeq(8), bad_seq),
        ])
        .unwrap_err();
    assert!(err.message.contains("commit_seq"));
    let (c1, c2) = ring.batch_buf_capacities();
    assert!(c1 <= ring::WAL_SCRATCH_RETAIN_BYTES, "batch_buf1 cap {c1} exceeded retain limit after error");
    assert!(c2 <= ring::WAL_SCRATCH_RETAIN_BYTES, "batch_buf2 cap {c2} exceeded retain limit after error");
}

#[test]
fn validate_v2_commit_frame_buf_rejects_bad_kind_reserved_and_seq() {
    let valid = encode_v2_commit_frame(&commit_frame(2, 1, 0x22), 4096, 1).unwrap();
    let crc_off = ring_codec::validate_v2_commit_frame_buf(&valid, CommitSeq(2), 4096).unwrap();
    assert_eq!(crc_off, WAL_V2_FRAME_HEADER_LEN + ENTRY_ID_LEN + 4096);

    assert!(
        ring_codec::validate_v2_commit_frame_buf(&valid, CommitSeq(2), 1234)
            .unwrap_err()
            .message
            .contains("page size")
    );

    let mut bad_kind = valid.clone();
    bad_kind[4..8].copy_from_slice(&WAL_V2_FRAME_WRAP_PAD.to_le_bytes());
    assert!(
        ring_codec::validate_v2_commit_frame_buf(&bad_kind, CommitSeq(2), 4096)
            .unwrap_err()
            .message
            .contains("frame_kind")
    );

    let mut bad_reserved = valid.clone();
    bad_reserved[52..56].copy_from_slice(&1u32.to_le_bytes());
    assert!(
        ring_codec::validate_v2_commit_frame_buf(&bad_reserved, CommitSeq(2), 4096)
            .unwrap_err()
            .message
            .contains("reserved")
    );

    assert!(
        ring_codec::validate_v2_commit_frame_buf(&valid, CommitSeq(9), 4096)
            .unwrap_err()
            .message
            .contains("commit_seq")
    );

    // A-4: reject entry_count/payload_len mismatch, align_up_4k != padded_len, and bad frame meta.
    let mut bad_entry_count = valid.clone();
    bad_entry_count[48..52].copy_from_slice(&2u32.to_le_bytes());
    assert!(
        ring_codec::validate_v2_commit_frame_buf(&bad_entry_count, CommitSeq(2), 4096)
            .unwrap_err()
            .message
            .contains("payload_len")
    );

    let mut bad_align_padded = vec![0u8; 8192];
    bad_align_padded[..valid.len()].copy_from_slice(&valid);
    // Keep payload_len for 1 entry (4104 -> aligned 8192) — valid; shrink to 0 entries in 8192 buf -> mismatch.
    bad_align_padded[48..52].copy_from_slice(&0u32.to_le_bytes());
    bad_align_padded[56..64].copy_from_slice(&0u64.to_le_bytes());
    assert!(
        ring_codec::validate_v2_commit_frame_buf(&bad_align_padded, CommitSeq(2), 4096)
            .unwrap_err()
            .message
            .contains("padded_len")
    );

    let mut bad_dir_root = valid.clone();
    bad_dir_root[24..32].copy_from_slice(&99u64.to_le_bytes());
    assert!(
        ring_codec::validate_v2_commit_frame_buf(&bad_dir_root, CommitSeq(2), 4096)
            .unwrap_err()
            .message
            .contains("directory_root")
    );

    let mut bad_encrypted = valid.clone();
    bad_encrypted[40..48].copy_from_slice(&crate::format::consts::FEATURE_ENCRYPTED_PAGES.to_le_bytes());
    assert_eq!(
        ring_codec::validate_v2_commit_frame_buf(&bad_encrypted, CommitSeq(2), 4096)
            .unwrap_err()
            .sqlstate
            .code(),
        "0A000"
    );

    let mut bad_page_size_frame = valid.clone();
    // Same frame buffer validated against a different valid page size (8192 != 4096).
    assert!(
        ring_codec::validate_v2_commit_frame_buf(&bad_page_size_frame, CommitSeq(2), 8192)
            .unwrap_err()
            .message
            .contains("payload_len")
    );
    bad_page_size_frame[56..64].copy_from_slice(&0u64.to_le_bytes());
    assert!(
        ring_codec::validate_v2_commit_frame_buf(&bad_page_size_frame, CommitSeq(2), 4096)
            .unwrap_err()
            .message
            .contains("payload_len")
    );

    let mem = MemVfs::new();
    let vfs = Arc::new(RingCountVfs::new(mem));
    let sb = sample_sb();
    let path = Path::new("/commit_buf_validate.wal");
    let mut ring = WalRing::create_unchecked_min(
        vfs,
        path,
        sample_hdr(&sb, 0),
        64 * 1024,
        SyncMode::Off,
        WalSyncMethod::Fdatasync,
    )
    .unwrap();
    assert!(ring.append_encoded_batch(&mut [(CommitSeq(2), bad_kind)]).unwrap_err().message.contains("frame_kind"));
    assert!(ring.append_encoded_batch(&mut [(CommitSeq(2), bad_reserved)]).unwrap_err().message.contains("reserved"));
    assert!(ring.append_encoded_batch(&mut [(CommitSeq(2), bad_entry_count)]).unwrap_err().message.contains("payload_len"));
    assert!(ring.append_encoded_batch(&mut [(CommitSeq(2), bad_align_padded)]).unwrap_err().message.contains("padded_len"));
    assert!(ring.append_encoded_batch(&mut [(CommitSeq(2), bad_dir_root)]).unwrap_err().message.contains("directory_root"));
    assert!(ring.append_encoded_batch(&mut [(CommitSeq(3), valid)]).unwrap_err().message.contains("commit_seq"));
}

#[test]
fn ring_checkpoint_into_skips_redundant_reset_on_stale_prior_epoch_at_head() {
    let mem = MemVfs::new();
    let vfs = Arc::new(RingCountVfs::new(mem.clone()));
    let db_path = Path::new("/stale_head_ckpt.pga");
    let wal_path = wal_path_for(db_path);
    let c = Container::create_with(
        vfs.clone(),
        db_path,
        &CreateOptions {
            page_size: 4096,
            sync: SyncMode::Full,
            micro_wal: true,
            wal_ring_bytes: WAL_V2_MIN_RING_BYTES,
            ..Default::default()
        },
    )
    .unwrap();
    let sb = c.superblock();
    let (mut ring, _) = WalRing::open(
        vfs.clone(),
        &wal_path,
        &sb,
        0,
        SyncMode::Full,
        WalSyncMethod::FsyncWritethrough,
    )
    .unwrap();
    ring.append_commit(&commit_frame(2, 1, 0x22)).unwrap();
    ring.advance_header(sb.commit_seq, 0, 0).unwrap();
    assert_eq!(ring.header().wal_epoch, 2);

    // Simulate a reordered power loss that left a stale prior-epoch frame directly at head_offset.
    let mut raw = mem.read_bytes(&wal_path).unwrap();
    let stale = encode_v2_commit_frame(&commit_frame(2, 1, 0x22), 4096, 1).unwrap();
    raw[WAL_V2_RING_OFFSET as usize..WAL_V2_RING_OFFSET as usize + stale.len()].copy_from_slice(&stale);
    mem.write_bytes(&wal_path, raw);

    vfs.reset_counts();
    assert_eq!(ring.checkpoint_into(&c, 0).unwrap(), None);
    assert_eq!(vfs.c.writes.load(Ordering::Relaxed), 0, "must not perform redundant reset write");
    assert_eq!(vfs.c.sync_withs.load(Ordering::Relaxed), 0, "must not perform redundant reset sync");
    assert_eq!(ring.header().wal_epoch, 2);
}

#[test]
fn ring_advance_header_zeroes_new_head_slot_and_poisons_on_write_failure() {
    let mem = MemVfs::new();
    let vfs = Arc::new(RingCountVfs::new(mem.clone()));
    let sb = sample_sb();
    let path = Path::new("/zero_head.wal");
    let ring_bytes = 64 * 1024;
    let mut ring = WalRing::create_unchecked_min(
        vfs.clone(),
        path,
        sample_hdr(&sb, 0),
        ring_bytes,
        SyncMode::Full,
        WalSyncMethod::Fdatasync,
    )
    .unwrap();

    // Populate offsets [0..8192] and [8192..16384] with epoch=1 frames.
    ring.append_commit(&commit_frame(2, 1, 0x22)).unwrap();
    ring.append_commit(&commit_frame(3, 2, 0x33)).unwrap();

    // Advance to new_head = 0: the 4 KiB header slot at ring offset 0 must be completely zeroed
    // and synced before flipping the ping-pong header slot (2 writes, 2 sync_with barriers).
    vfs.reset_counts();
    ring.advance_header(CommitSeq(3), 0, 0).unwrap();
    assert_eq!(vfs.c.writes.load(Ordering::Relaxed), 2);
    assert_eq!(vfs.c.sync_withs.load(Ordering::Relaxed), 2);
    let raw = mem.read_bytes(path).unwrap();
    let head0 = &raw[WAL_V2_RING_OFFSET as usize..(WAL_V2_RING_OFFSET + WAL_ALIGN) as usize];
    assert!(head0.iter().all(|&b| b == 0), "new_head=0 4 KiB slot must be zeroed");

    // Advance to non-zero new_head = 8192: the 4 KiB header slot at ring offset 8192 must be zeroed.
    ring.advance_header(CommitSeq(3), 0, 8192).unwrap();
    let raw2 = mem.read_bytes(path).unwrap();
    let head8k = &raw2[(WAL_V2_RING_OFFSET + 8192) as usize..(WAL_V2_RING_OFFSET + 8192 + WAL_ALIGN) as usize];
    assert!(head8k.iter().all(|&b| b == 0), "new_head=8192 4 KiB slot must be zeroed");

    // Verify recovery sees clean zeroed end with zero frames and no truncated_tail.
    let mut sb_after = sb;
    sb_after.commit_seq = CommitSeq(3);
    let f = vfs.open(path, OpenMode::ReadOnly).unwrap();
    let rep = read_valid_frames(f.as_ref(), path, &sb_after, 0).unwrap();
    assert!(rep.frames.is_empty());
    assert!(!rep.truncated_tail);
    assert!(rep.stop_reason.is_none());
    drop(f);

    // Inject write failure on the very next write (the zeroing write of new_head).
    vfs.reset_counts();
    vfs.c.fail_write_after.store(1, Ordering::Release);
    assert!(ring.advance_header(CommitSeq(4), 0, 16384).is_err());
    assert!(ring.is_poisoned());
    assert_eq!(ring.header().wal_epoch, 3, "header must not advance when zeroing fails");
    assert_eq!(ring.header().head_offset, 8192);

    // Inject sync failure on the intermediate barrier after zeroing `new_head`:
    // the flipped header slot write must not execute.
    let vfs2 = Arc::new(RingCountVfs::new(MemVfs::new()));
    let mut ring2 = WalRing::create_unchecked_min(
        vfs2.clone(),
        Path::new("/zero_head_sync_fail.wal"),
        sample_hdr(&sb, 0),
        ring_bytes,
        SyncMode::Full,
        WalSyncMethod::Fdatasync,
    )
    .unwrap();
    vfs2.reset_counts();
    vfs2.c.fail_sync_with.store(true, Ordering::Release);
    assert!(ring2.advance_header(CommitSeq(2), 0, 8192).is_err());
    assert!(ring2.is_poisoned());
    assert_eq!(vfs2.c.writes.load(Ordering::Relaxed), 1, "header slot must not be written before zeroing sync completes");
    assert_eq!(vfs2.c.sync_withs.load(Ordering::Relaxed), 1);
    assert_eq!(ring2.header().wal_epoch, 1);
    assert_eq!(ring2.header().head_offset, 0);
}
