use super::*;
use crate::container::options::{CreateOptions, SyncMode};
use crate::format::consts::PAGE_HEADER_LEN;
use crate::io::{FileIo, LockMode, MemVfs, OpenMode, Vfs};
use crate::roots::PrefixU64Roots;
use std::path::Path;
use std::sync::mpsc;

fn mk() -> (Arc<MemVfs>, Container) {
    let vfs = Arc::new(MemVfs::new());
    let opts = CreateOptions { sync: SyncMode::Off, ..CreateOptions::default() };
    let c = Container::create_with(vfs.clone(), Path::new("/db.pga"), &opts).unwrap();
    (vfs, c)
}

fn commit_kv(c: &Container, key: &[u8], val: &[u8], set_feature: bool) -> PageId {
    let mut w = c.begin_write().unwrap();
    let dkey = b"Rmain";
    let old = w
        .get(w.directory_root(), dkey)
        .unwrap()
        .map(|v| PageId(u64::from_le_bytes(v.as_slice().try_into().unwrap())))
        .unwrap_or(PageId::NONE);
    let nr = w.put(old, key, val).unwrap().root;
    let nd = w.put(w.directory_root(), dkey, &nr.0.to_le_bytes()).unwrap().root;
    w.set_directory_root(nd);
    if set_feature {
        w.require_feature(FEATURE_HISTORY_RECLAIM);
    }
    w.commit().unwrap();
    nr
}

#[test]
fn coalesce_skips_none_and_merges_runs() {
    let ids = vec![PageId(0), PageId(1), PageId(2), PageId(3), PageId(6), PageId(7), PageId(10)];
    let ranges = coalesce_page_ranges(8192, &ids);
    assert_eq!(ranges, vec![(8192, 3 * 8192), (8192 + 5 * 8192, 2 * 8192), (8192 + 9 * 8192, 8192)]);
    assert!(coalesce_page_ranges(8192, &[]).is_empty());
}

#[test]
fn thresholds_warnings_and_reserve() {
    assert_eq!(reclaim_garbage_threshold(0), RECLAIM_MIN_GARBAGE_BYTES);
    assert_eq!(reclaim_garbage_threshold(1024 * 1024 * 1024), 512 * 1024 * 1024);

    assert!(disk_usage_warning(79, 100, "history").is_none());
    assert!(disk_usage_warning(80, 100, "history").unwrap().contains("80%"));
    assert!(disk_usage_warning(95, 100, "disk").unwrap().contains("90%"));

    let limit = 1000;
    assert!(apparent_size_warning(249, limit).is_none());
    assert!(apparent_size_warning(250, limit).unwrap().contains("25%"));

    let reserve = DiskReserve { reserve_pages: 10 };
    assert_eq!(reserve.reserve_bytes(8192), 81920);
    let e = reserve.allow_write(81920, 8192, WritePurpose::Normal).unwrap_err();
    assert_eq!(e.sqlstate, SqlState::DISK_FULL);
    assert!(reserve.allow_write(81920, 8192, WritePurpose::HistoryTrim).is_ok());
    assert!(reserve.allow_write(0, 8192, WritePurpose::DropOrTruncate).is_ok());
    assert!(reserve.allow_write(81921, 8192, WritePurpose::Normal).is_ok());
}

#[test]
fn report_only_agrees_with_doctor_and_respects_pins_and_grace() {
    let (vfs, c) = mk();
    let (resolver, coord, t0) = (PrefixU64Roots::new(b"R"), ReclaimCoordinator::new(), Instant::now());
    let grace = std::time::Duration::from_micros(RECLAIM_GRACE_US);
    let r1 = commit_kv(&c, b"k", b"v1", true);
    let _r2 = commit_kv(&c, b"k", b"v2", true);
    let _r3 = commit_kv(&c, b"k", b"v3", true);
    let pin = coord.pins().pin_roots(CommitSeq(2), PageId::NONE, vec![r1], c.snapshot().pager().file().identity().ok());
    let (snap, cands) = reclaim_mark_at(&c, &resolver, &coord, 1, 1_000_000, t0).unwrap();
    assert!(!cands.candidates.contains(&r1), "pinned PageId root must stay marked");
    let cmp = compare_with_doctor(&snap, &resolver, &cands).unwrap();
    assert!(cmp.agrees && cmp.only_in_doctor.contains(&r1), "false candidates: {:?}", cmp.false_candidates);
    let ro_cfg = ReclaimConfig { mode: ReclaimMode::ReportOnly, page_generation: 1, ..Default::default() };
    let rep = reclaim_punch_at(&c, &coord, &ro_cfg, 1_000_000 + RECLAIM_GRACE_US, t0 + grace).unwrap();
    assert_eq!((rep.punched_pages, rep.skipped_reason.as_deref()), (0, Some("report-only mode")));
    drop(pin);
    let (_snap, cands) = reclaim_mark_at(&c, &resolver, &coord, 1, 2_000_000, t0).unwrap();
    assert!(cands.candidates.contains(&r1));
    let punch_cfg = ReclaimConfig { mode: ReclaimMode::Punch, grace_us: 1, page_generation: 1, ..Default::default() };
    // Wall clock jumping forward past grace without monotonic progress must NOT punch.
    let spoof = reclaim_punch_at(&c, &coord, &punch_cfg, 2_000_000 + RECLAIM_GRACE_US, t0).unwrap();
    assert_eq!((spoof.punched_pages, spoof.grace_remaining_us), (0, RECLAIM_GRACE_US));
    let early = reclaim_punch_at(&c, &coord, &punch_cfg, 2_000_000 + RECLAIM_GRACE_US - 1, t0 + grace - std::time::Duration::from_micros(1)).unwrap();
    assert_eq!((early.punched_pages, early.grace_remaining_us), (0, 1));
    let done = reclaim_punch_at(&c, &coord, &punch_cfg, 2_000_000 + RECLAIM_GRACE_US, t0 + grace).unwrap();
    assert_eq!(done.punched_pages, cands.candidates.len() as u64);
    assert!(done.punch_supported);

    // Punched page is all zeros and fails checksum verification with XX001.
    let err = c.snapshot().pager().read_page_uncached(r1).unwrap_err();
    assert_eq!(err.sqlstate, SqlState::DATA_CORRUPTED);
    assert_eq!(err.detail.as_deref(), Some("page is all zeroes"));

    // Doctor still reports clean (unreachable zeroed pages are Info, not Error).
    let doc = c.verify(&resolver, VerifyLevel::Full).unwrap();
    assert!(doc.is_ok(), "{:?}", doc.issues);
    let bytes = vfs.read_bytes(Path::new("/db.pga")).unwrap();
    let start = page_offset(8192, r1) as usize;
    assert!(bytes[start..start + PAGE_HEADER_LEN].iter().all(|&b| b == 0));
}

#[test]
fn atomic_read_and_pin_blocks_interleaved_reclaim() {
    let (_vfs, c) = mk();
    let resolver = PrefixU64Roots::new(b"R");
    let coord = ReclaimCoordinator::new();
    let r1 = commit_kv(&c, b"k", b"v1", true);

    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let c_reader = c.clone();
    let coord_reader = coord.clone();
    let reader = std::thread::spawn(move || {
        coord_reader
            .read_and_pin_with_hook(
                &c_reader,
                |snap| {
                    entered_tx.send(snap.commit_seq()).unwrap();
                    release_rx.recv().unwrap();
                },
                |_snap| Ok((vec![r1], ())),
            )
            .unwrap()
    });

    assert_eq!(entered_rx.recv().unwrap(), CommitSeq(2));
    // Advance head twice while the reader is between snapshot read and pin registration.
    let _r2 = commit_kv(&c, b"k", b"v2", true);
    let _r3 = commit_kv(&c, b"k", b"v3", true);

    // Concurrent reclaim tries to mark; it MUST wait until reader finishes pinning r1.
    let (mark_tx, mark_rx) = mpsc::channel();
    let c_gc = c.clone();
    let coord_gc = coord.clone();
    let gc = std::thread::spawn(move || {
        let (_s, cands) = reclaim_mark(&c_gc, &resolver, &coord_gc, 0, 5_000_000).unwrap();
        mark_tx.send(cands).unwrap();
    });
    assert!(mark_rx.recv_timeout(std::time::Duration::from_millis(50)).is_err());

    release_tx.send(()).unwrap();
    let (_snap, _guard, ()) = reader.join().unwrap();
    let cands = mark_rx.recv().unwrap();
    gc.join().unwrap();
    assert!(!cands.candidates.contains(&r1), "interleaved reclaim must see pinned r1");
}

#[test]
fn punch_refused_without_feature_bit_and_invalidated_by_generation_change() {
    let (_vfs, c) = mk();
    let resolver = PrefixU64Roots::new(b"R");
    let coord = ReclaimCoordinator::new();
    let _r1 = commit_kv(&c, b"k", b"v1", false);
    let _r2 = commit_kv(&c, b"k", b"v2", false);
    let _r3 = commit_kv(&c, b"k", b"v3", false);

    let (t0, after) = (Instant::now(), Instant::now() + std::time::Duration::from_micros(RECLAIM_GRACE_US));
    let (_snap, cands) = reclaim_mark_at(&c, &resolver, &coord, 1, 0, t0).unwrap();
    assert!(!cands.candidates.is_empty());
    let mismatch = ReclaimConfig { mode: ReclaimMode::Punch, page_generation: 2, ..Default::default() };
    let rep = reclaim_punch_at(&c, &coord, &mismatch, RECLAIM_GRACE_US, after).unwrap();
    assert_eq!(rep.skipped_reason.as_deref(), Some("file identity or generation changed"));
    assert!(coord.candidates().is_none());
    reclaim_mark_at(&c, &resolver, &coord, 1, 0, t0).unwrap();
    let punch = ReclaimConfig { mode: ReclaimMode::Punch, page_generation: 1, ..Default::default() };
    let err = reclaim_punch_at(&c, &coord, &punch, RECLAIM_GRACE_US, after).unwrap_err();
    assert_eq!(err.sqlstate, SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE);
}

#[test]
fn compact_and_reclaim_exclude_each_other() {
    let (_vfs, c) = mk();
    let resolver = PrefixU64Roots::new(b"R");
    let coord = ReclaimCoordinator::new();
    commit_kv(&c, b"k", b"v1", true);
    let guard = coord.lock_maintenance();
    let rep = reclaim_run(&c, &resolver, &coord, &ReclaimConfig::default(), 0).unwrap();
    assert_eq!(rep.skipped_reason.as_deref(), Some("compaction in progress"));
    drop(guard);
}

#[derive(Debug)]
struct NoPunchFile(Box<dyn FileIo>);
impl FileIo for NoPunchFile {
    fn identity(&self) -> io::Result<(u64, u64)> { self.0.identity() }
    fn read_at(&self, o: u64, b: &mut [u8]) -> io::Result<usize> { self.0.read_at(o, b) }
    fn write_at(&self, o: u64, b: &[u8]) -> io::Result<usize> { self.0.write_at(o, b) }
    fn sync_data(&self) -> io::Result<()> { self.0.sync_data() }
    fn sync_all(&self) -> io::Result<()> { self.0.sync_all() }
    fn len(&self) -> io::Result<u64> { self.0.len() }
    fn set_len(&self, l: u64) -> io::Result<()> { self.0.set_len(l) }
    fn try_lock(&self, m: LockMode) -> io::Result<()> { self.0.try_lock(m) }
    fn unlock(&self) -> io::Result<()> { self.0.unlock() }
}

#[derive(Debug)]
struct NoPunchVfs(MemVfs);
impl Vfs for NoPunchVfs {
    fn open(&self, p: &Path, m: OpenMode) -> io::Result<Box<dyn FileIo>> {
        Ok(Box::new(NoPunchFile(self.0.open(p, m)?)))
    }
    fn exists(&self, p: &Path) -> io::Result<bool> { self.0.exists(p) }
    fn rename(&self, a: &Path, b: &Path) -> io::Result<()> { self.0.rename(a, b) }
    fn remove_file(&self, p: &Path) -> io::Result<()> { self.0.remove_file(p) }
    fn sync_dir(&self, d: &Path) -> io::Result<()> { self.0.sync_dir(d) }
}

#[test]
fn unsupported_punch_hole_fails_safe() {
    let vfs: Arc<dyn Vfs> = Arc::new(NoPunchVfs(MemVfs::new()));
    let opts = CreateOptions { sync: SyncMode::Off, ..CreateOptions::default() };
    let c = Container::create_with(vfs, Path::new("/nopunch.pga"), &opts).unwrap();
    assert!(!probe_punch_hole(&c));
    commit_kv(&c, b"k", b"v1", true);
    commit_kv(&c, b"k", b"v2", true);
    commit_kv(&c, b"k", b"v3", true);
    let coord = ReclaimCoordinator::new();
    let cfg = ReclaimConfig { mode: ReclaimMode::Punch, ..Default::default() };
    let t0 = Instant::now();
    reclaim_mark_at(&c, &PrefixU64Roots::new(b"R"), &coord, 0, 0, t0).unwrap();
    let rep = reclaim_punch_at(&c, &coord, &cfg, RECLAIM_GRACE_US, t0 + std::time::Duration::from_micros(RECLAIM_GRACE_US)).unwrap();
    assert!(!rep.punch_supported);
    assert_eq!(rep.punched_pages, 0);
    assert_eq!(rep.skipped_reason.as_deref(), Some("hole punching unsupported"));
}

#[test]
fn punch_checks_durable_feature_bit_not_deferred_in_memory_sb() {
    let (_vfs, c) = mk();
    let resolver = PrefixU64Roots::new(b"R");
    let coord = ReclaimCoordinator::new();
    // Durable commits lack FEATURE_HISTORY_RECLAIM.
    let _r1 = commit_kv(&c, b"k", b"v1", false);
    let _r2 = commit_kv(&c, b"k", b"v2", false);
    // Deferred commit sets FEATURE_HISTORY_RECLAIM only in memory.
    {
        let mut w = c.begin_write().unwrap();
        let nr = w.put(w.directory_root(), b"k", b"v3").unwrap().root;
        w.set_directory_root(nr);
        w.require_feature(FEATURE_HISTORY_RECLAIM);
        w.commit_deferred().unwrap();
    }
    let (t0, after) = (Instant::now(), Instant::now() + std::time::Duration::from_micros(RECLAIM_GRACE_US));
    reclaim_mark_at(&c, &resolver, &coord, 0, 0, t0).unwrap();
    let cfg = ReclaimConfig { mode: ReclaimMode::Punch, ..Default::default() };
    let err = reclaim_punch_at(&c, &coord, &cfg, RECLAIM_GRACE_US, after).unwrap_err();
    assert_eq!(err.sqlstate, SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE);
    c.flush_durable().unwrap();
    let rep = reclaim_punch_at(&c, &coord, &cfg, RECLAIM_GRACE_US, after).unwrap();
    assert!(rep.skipped_reason.is_none());
}
