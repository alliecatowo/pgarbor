use super::*;
use crate::container::options::{CompactOptions, CreateOptions, OpenOptions};
use crate::io::MemVfs;
use crate::roots::PrefixU64Roots;

fn put_kv(c: &Container, k: &[u8], v: &[u8]) {
    let mut t = c.begin_write().unwrap();
    let dir = t.directory_root();
    let nd = t.put(dir, k, v).unwrap().root;
    t.set_directory_root(nd);
    t.commit().unwrap();
}

fn put_tree_kv(c: &Container, tree: &str, k: &[u8], v: &[u8]) {
    let mut t = c.begin_write().unwrap();
    let dir = t.directory_root();
    let dkey = format!("R{tree}").into_bytes();
    let root = match t.get(dir, &dkey).unwrap() {
        Some(bytes) => PageId(u64::from_le_bytes(bytes.as_slice().try_into().unwrap())),
        None => PageId::NONE,
    };
    let nr = t.put(root, k, v).unwrap().root;
    let nd = t.put(dir, &dkey, &nr.0.to_le_bytes()).unwrap().root;
    t.set_directory_root(nd);
    t.commit().unwrap();
}

fn read_tree_kv(snap: &Snapshot, tree: &str, k: &[u8]) -> Option<Vec<u8>> {
    let dkey = format!("R{tree}").into_bytes();
    let bytes = snap.directory().get(&dkey).unwrap()?;
    let root = PageId(u64::from_le_bytes(bytes.as_slice().try_into().unwrap()));
    snap.tree(root).unwrap().get(k).unwrap()
}

fn copts() -> CreateOptions {
    CreateOptions { sync: SyncMode::Off, ..CreateOptions::default() }
}

fn bopts() -> BackupOptions {
    BackupOptions { sync: SyncMode::Off, ..BackupOptions::default() }
}

fn ropts(target: Option<RecoveryTarget>) -> RestoreOptions {
    RestoreOptions {
        sync: SyncMode::Off,
        overwrite: true,
        verify: VerifyLevel::Full,
        target,
    }
}

#[test]
fn full_backup_under_writes_restores_equal() {
    let vfs = Arc::new(MemVfs::new());
    let src = Path::new("/db/live.pga");
    let bak = Path::new("/bak/full.pgbak");
    let dst = Path::new("/restore/restored.pga");
    let resolver = PrefixU64Roots::new(b"R");

    let c = Container::create_with(vfs.clone(), src, &copts()).unwrap();
    record_writable_open(&c).unwrap();
    for i in 0..20u32 {
        put_tree_kv(&c, "main", &i.to_be_bytes(), format!("v{i}").as_bytes());
    }
    // Snapshot taken while more writes happen afterwards.
    let snap = c.snapshot();
    for i in 20..40u32 {
        put_tree_kv(&c, "main", &i.to_be_bytes(), format!("v{i}").as_bytes());
    }
    let rep = write_backup(vfs.clone(), &snap, bak, None, &bopts()).unwrap();
    assert_eq!(rep.kind, BackupKind::Full);
    assert_eq!(rep.commit_seq, snap.commit_seq().0);

    let rrep = restore_from_backups(vfs.clone(), dst, bak, &[], &[], &resolver, &ropts(None)).unwrap();
    assert_eq!(rrep.commit_seq, snap.commit_seq().0);

    let restored = Container::open_with(
        vfs.clone(),
        dst,
        &OpenOptions { read_only: true, sync: SyncMode::Off, verify: VerifyLevel::Full, ..OpenOptions::default() },
    )
    .unwrap();
    let rsnap = restored.snapshot();
    for i in 0..20u32 {
        assert_eq!(read_tree_kv(&rsnap, "main", &i.to_be_bytes()).as_deref(), Some(format!("v{i}").as_bytes()));
    }
    assert_eq!(read_tree_kv(&rsnap, "main", &25u32.to_be_bytes()), None);
}

#[test]
fn incremental_after_reset_restores_revived_and_new_pages() {
    let vfs = Arc::new(MemVfs::new());
    let src = Path::new("/db/live.pga");
    let full = Path::new("/bak/full.pgbak");
    let inc = Path::new("/bak/inc1.pgbak");
    let dst = Path::new("/restore/out.pga");
    let resolver = PrefixU64Roots::new(b"R");

    let c = Container::create_with(vfs.clone(), src, &copts()).unwrap();
    record_writable_open(&c).unwrap();
    put_tree_kv(&c, "main", b"k1", b"old_root_value");
    let old_root_bytes = c.snapshot().directory().get(b"Rmain").unwrap().unwrap();
    // Move head forward before taking the full backup (old_root remains non-free in file).
    put_tree_kv(&c, "main", b"k1", b"before_reset_value");
    put_tree_kv(&c, "main", b"k2", b"second");
    let full_rep = write_backup(vfs.clone(), &c.snapshot(), full, None, &bopts()).unwrap();

    // Simulate branch reset back to `old_root`, then write new data.
    put_kv(&c, b"Rmain", &old_root_bytes);
    put_tree_kv(&c, "main", b"k3", b"after_reset_value");
    let expected_snap = c.snapshot();
    let inc_rep = write_backup(vfs.clone(), &expected_snap, inc, Some(full), &bopts()).unwrap();
    assert_eq!(inc_rep.kind, BackupKind::Incremental);
    assert!(inc_rep.base_page_count == full_rep.page_count);
    assert!(inc_rep.pages_written < full_rep.pages_written + inc_rep.page_count);

    restore_from_backups(
        vfs.clone(),
        dst,
        full,
        &[inc.to_path_buf()],
        &[],
        &resolver,
        &ropts(None),
    )
    .unwrap();

    let restored = Container::open_with(
        vfs,
        dst,
        &OpenOptions { read_only: true, sync: SyncMode::Off, verify: VerifyLevel::Full, ..OpenOptions::default() },
    )
    .unwrap();
    let rsnap = restored.snapshot();
    assert_eq!(read_tree_kv(&rsnap, "main", b"k1").as_deref(), Some(b"old_root_value".as_slice()));
    assert_eq!(read_tree_kv(&rsnap, "main", b"k2"), None);
    assert_eq!(read_tree_kv(&rsnap, "main", b"k3").as_deref(), Some(b"after_reset_value".as_slice()));
}

#[test]
fn diverged_source_and_compaction_are_refused() {
    let vfs = Arc::new(MemVfs::new());
    let src = Path::new("/db/live.pga");
    let copy = Path::new("/db/restored_copy.pga");
    let full = Path::new("/bak/full.pgbak");
    let inc_bad = Path::new("/bak/inc_bad.pgbak");
    let inc_fb = Path::new("/bak/inc_fb.pgbak");
    let resolver = PrefixU64Roots::new(b"R");

    let c = Container::create_with(vfs.clone(), src, &copts()).unwrap();
    record_writable_open(&c).unwrap();
    put_tree_kv(&c, "main", b"a", b"1");
    // Snapshot the file bytes BEFORE the full backup commit (simulates restoring an older copy).
    let older_bytes = vfs.read_bytes(src).unwrap();
    put_tree_kv(&c, "main", b"b", b"2");
    put_tree_kv(&c, "main", b"c", b"3");
    write_backup(vfs.clone(), &c.snapshot(), full, None, &bopts()).unwrap();

    // Reopen the older copy as a new writer and write past the backup commit sequence.
    vfs.write_bytes(copy, older_bytes);
    let c_copy = Container::open_with(
        vfs.clone(),
        copy,
        &OpenOptions { sync: SyncMode::Off, ..OpenOptions::default() },
    )
    .unwrap();
    record_writable_open(&c_copy).unwrap();
    for i in 0..5 {
        put_tree_kv(&c_copy, "main", format!("x{i}").as_bytes(), b"div");
    }
    assert!(c_copy.commit_seq().0 > c.commit_seq().0);
    let err = write_backup(vfs.clone(), &c_copy.snapshot(), inc_bad, Some(full), &bopts()).unwrap_err();
    assert_eq!(err.sqlstate, SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE);

    // With fallback_full, it automatically takes a full backup instead.
    let fb = write_backup(
        vfs.clone(),
        &c_copy.snapshot(),
        inc_fb,
        Some(full),
        &BackupOptions { fallback_full: true, ..bopts() },
    )
    .unwrap();
    assert_eq!(fb.kind, BackupKind::Full);
    assert!(fb.fell_back_to_full);

    // Compaction bumps page_generation and refuses incremental against pre-compact backup.
    c.compact(&resolver, &CompactOptions::default()).unwrap();
    bump_page_generation(&c).unwrap();
    let err = write_backup(vfs, &c.snapshot(), inc_bad, Some(full), &bopts()).unwrap_err();
    assert_eq!(err.sqlstate, SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE);
    assert!(err.message.contains("page generation"));
}

#[test]
fn pitr_archive_segments_restore_to_target_lsn_and_time() {
    let vfs = Arc::new(MemVfs::new());
    let src = Path::new("/db/live.pga");
    let full = Path::new("/bak/full.pgbak");
    let seg1 = Path::new("/arc/0001.pgarc");
    let seg2 = Path::new("/arc/0002.pgarc");
    let dst = Path::new("/restore/pitr.pga");
    let resolver = PrefixU64Roots::new(b"R");

    let c = Container::create_with(vfs.clone(), src, &copts()).unwrap();
    record_writable_open(&c).unwrap();
    put_tree_kv(&c, "main", b"k", b"v0");
    write_backup(
        vfs.clone(),
        &c.snapshot(),
        full,
        None,
        &BackupOptions { created_unix_ms: Some(1_000), ..bopts() },
    )
    .unwrap();

    put_tree_kv(&c, "main", b"k", b"v1");
    let s1 = write_archive_segment(
        vfs.clone(),
        &c.snapshot(),
        seg1,
        None,
        1,
        &BackupOptions { created_unix_ms: Some(2_000), ..bopts() },
    )
    .unwrap();

    put_tree_kv(&c, "main", b"k", b"v2");
    write_archive_segment(
        vfs.clone(),
        &c.snapshot(),
        seg2,
        Some(seg1),
        2,
        &BackupOptions { created_unix_ms: Some(3_000), ..bopts() },
    )
    .unwrap();

    // Restore by target LSN = seg1.
    restore_from_backups(
        vfs.clone(),
        dst,
        full,
        &[],
        &[seg2.to_path_buf(), seg1.to_path_buf()],
        &resolver,
        &ropts(Some(RecoveryTarget::Lsn(s1.commit_lsn))),
    )
    .unwrap();
    let r1 = Container::open_with(
        vfs.clone(),
        dst,
        &OpenOptions { read_only: true, sync: SyncMode::Off, ..OpenOptions::default() },
    )
    .unwrap();
    assert_eq!(read_tree_kv(&r1.snapshot(), "main", b"k").as_deref(), Some(b"v1".as_slice()));

    // Restore by target timestamp = 2500 -> stops at seg1 (2000 <= 2500 < 3000).
    restore_from_backups(
        vfs.clone(),
        dst,
        full,
        &[],
        &[seg1.to_path_buf(), seg2.to_path_buf()],
        &resolver,
        &ropts(Some(RecoveryTarget::TimestampUnixMs(2_500))),
    )
    .unwrap();
    let r2 = Container::open_with(
        vfs,
        dst,
        &OpenOptions { read_only: true, sync: SyncMode::Off, ..OpenOptions::default() },
    )
    .unwrap();
    assert_eq!(read_tree_kv(&r2.snapshot(), "main", b"k").as_deref(), Some(b"v1".as_slice()));
}

#[test]
fn refuses_known_pg_archive_tools() {
    for cmd in [
        "pgbackrest --stanza=main archive-push %p",
        "/usr/local/bin/wal-g wal-push %p",
        "env FOO=1 wal-e wal-push %p",
        "barman-wal-archive backup srv %p",
        "pg_basebackup -D /tmp/b",
        "pg_receivewal -D /tmp/w",
        "pg_rewind --target-pgdata=/data",
    ] {
        let err = check_archive_command(cmd).unwrap_err();
        assert_eq!(err.sqlstate.code(), "0A000", "expected 0A000 for {cmd}");
    }
    assert!(check_archive_command("cp %p /backups/%f").is_ok());
    assert!(check_archive_command("pgarbor archive --dir /backups").is_ok());
}

#[test]
fn parse_lsn_and_timestamps() {
    assert_eq!(parse_lsn("0/1A2B3C").unwrap(), 0x1A2B3C);
    assert_eq!(parse_lsn("1/0").unwrap(), 1u64 << 32);
    assert_eq!(format_lsn(0x1_0000_0008), "1/8");
    assert_eq!(parse_timestamp_unix_ms("1970-01-01T00:00:01Z").unwrap(), 1_000);
    assert_eq!(parse_timestamp_unix_ms("1970-01-01 01:00:01+01:00").unwrap(), 1_000);
    assert_eq!(parse_timestamp_unix_ms("2026-12-23T10:14:05.250+00:00").unwrap(), 1_798_020_845_250);
    // Bare timestamp without offset is refused.
    assert!(parse_timestamp_unix_ms("2026-12-23T10:14:05").is_err());
}

#[test]
fn backup_start_stop_tracks_active_flag() {
    let vfs = Arc::new(MemVfs::new());
    let c = Container::create_with(vfs, Path::new("/b.pga"), &copts()).unwrap();
    let entry = start_backup("test-backup-flag", &c.snapshot());
    assert!(is_backup_active());
    let stopped = stop_backup("test-backup-flag").unwrap();
    assert_eq!(stopped.label, entry.label);
}

#[test]
fn encrypted_backup_and_restore_fail_closed_with_0a000() {
    use crate::io::{EncryptedVfs, EncryptionKey};

    let mem = Arc::new(MemVfs::new());
    let enc_vfs: Arc<dyn Vfs> = Arc::new(EncryptedVfs::new(
        mem.clone(),
        EncryptionKey::from_raw([0x33u8; 32]),
    ));
    let src = Path::new("/enc_bak/live.pga");
    let bak = Path::new("/enc_bak/full.pgbak");
    let dst = Path::new("/enc_bak/out.pga");
    let c = Container::create_with(enc_vfs.clone(), src, &copts()).unwrap();
    put_tree_kv(&c, "main", b"k", b"secret");
    let err = write_backup(enc_vfs.clone(), &c.snapshot(), bak, None, &bopts()).unwrap_err();
    assert_eq!(err.sqlstate.code(), "0A000");
    // Even with an unencrypted archive VFS, an encrypted source snapshot must fail closed.
    let err2 = write_backup(mem.clone(), &c.snapshot(), bak, None, &bopts()).unwrap_err();
    assert_eq!(err2.sqlstate.code(), "0A000");
    let err3 = write_archive_segment(
        mem,
        &c.snapshot(),
        Path::new("/enc_bak/0001.pgarc"),
        None,
        1,
        &bopts(),
    )
    .unwrap_err();
    assert_eq!(err3.sqlstate.code(), "0A000");
    let err4 = restore_from_backups(
        enc_vfs,
        dst,
        bak,
        &[],
        &[],
        &PrefixU64Roots::new(b"R"),
        &ropts(None),
    )
    .unwrap_err();
    assert_eq!(err4.sqlstate.code(), "0A000");
}

#[test]
fn backup_refuses_snapshot_with_unflushed_deferred_commits() {
    let vfs = Arc::new(MemVfs::new());
    let src = Path::new("/def_bak/live.pga");
    let bak = Path::new("/def_bak/full.pgbak");
    let c = Container::create_with(
        vfs.clone(),
        src,
        &CreateOptions { sync: SyncMode::Full, ..CreateOptions::default() },
    )
    .unwrap();
    {
        let mut w = c.begin_write().unwrap();
        let nr = w.put(w.directory_root(), b"k", b"deferred").unwrap().root;
        w.set_directory_root(nr);
        w.commit_deferred().unwrap();
    }
    let err = write_backup(vfs.clone(), &c.snapshot(), bak, None, &bopts()).unwrap_err();
    assert_eq!(err.sqlstate, SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE);
    c.flush_durable().unwrap();
    let rep = write_backup(vfs, &c.snapshot(), bak, None, &bopts()).unwrap();
    assert_eq!(rep.commit_seq, c.commit_seq().0);
}

#[test]
fn reclaim_punch_pauses_while_backup_active_for_same_db() {
    use crate::format::consts::FEATURE_HISTORY_RECLAIM;
    use crate::gc::reclaim::{reclaim_mark_at, reclaim_punch_at};
    use crate::gc::{ReclaimConfig, ReclaimCoordinator, ReclaimMode, RECLAIM_GRACE_US};
    use pgarbor_common::time::Instant;
    use std::time::Duration;
    let vfs = Arc::new(MemVfs::new());
    let opts = CreateOptions { sync: SyncMode::Off, ..CreateOptions::default() };
    let c = Container::create_with(vfs.clone(), Path::new("/bp_same.pga"), &opts).unwrap();
    let other = Container::create_with(vfs, Path::new("/bp_other.pga"), &opts).unwrap();
    let put = |c: &Container, v: &[u8]| {
        let mut w = c.begin_write().unwrap();
        let old = w.get(w.directory_root(), b"Rmain").unwrap()
            .map(|b| PageId(u64::from_le_bytes(b.as_slice().try_into().unwrap())))
            .unwrap_or(PageId::NONE);
        let nr = w.put(old, b"k", v).unwrap().root;
        let nd = w.put(w.directory_root(), b"Rmain", &nr.0.to_le_bytes()).unwrap().root;
        w.set_directory_root(nd);
        w.require_feature(FEATURE_HISTORY_RECLAIM);
        w.commit().unwrap();
    };
    put(&c, b"v1");
    put(&c, b"v2");
    put(&c, b"v3");
    let coord = ReclaimCoordinator::new();
    let t0 = Instant::now();
    let after_grace = t0 + Duration::from_micros(RECLAIM_GRACE_US);
    reclaim_mark_at(&c, &PrefixU64Roots::new(b"R"), &coord, 0, 0, t0).unwrap();

    struct StopOnDrop(&'static str);
    impl Drop for StopOnDrop {
        fn drop(&mut self) { let _ = stop_backup(self.0); }
    }
    let cfg = ReclaimConfig { mode: ReclaimMode::Punch, ..Default::default() };

    // Backup on an unrelated DB must not pause this container.
    let other_guard = StopOnDrop("reclaim-other-db-backup");
    start_backup("reclaim-other-db-backup", &other.snapshot());
    assert!(!is_backup_active_for(c.snapshot().db_uuid()));
    drop(other_guard);

    // Live backup on this DB pauses hole-punching and keeps staged candidates.
    let same_guard = StopOnDrop("reclaim-same-db-backup");
    start_backup("reclaim-same-db-backup", &c.snapshot());
    let paused = reclaim_punch_at(&c, &coord, &cfg, RECLAIM_GRACE_US, after_grace).unwrap();
    assert_eq!(paused.punched_pages, 0);
    assert_eq!(paused.skipped_reason.as_deref(), Some("backup in progress"));
    assert!(coord.candidates().is_some());

    // Stopping the backup lets the staged reclaim proceed immediately.
    drop(same_guard);
    let resumed = reclaim_punch_at(&c, &coord, &cfg, RECLAIM_GRACE_US, after_grace).unwrap();
    assert!(resumed.skipped_reason.is_none());
    assert!(resumed.punched_pages > 0);
}

#[test]
fn start_backup_not_starved_by_try_begin_punch() {
    use crate::backup::registry::waiting_backups_for;
    let vfs = Arc::new(MemVfs::new());
    let opts = CreateOptions { sync: SyncMode::Off, ..CreateOptions::default() };
    let c = Container::create_with(vfs.clone(), Path::new("/starve_a.pga"), &opts).unwrap();
    let other = Container::create_with(vfs, Path::new("/starve_b.pga"), &opts).unwrap();
    let uuid = c.snapshot().db_uuid();
    let other_uuid = other.snapshot().db_uuid();

    let punch_guard = try_begin_punch(uuid).expect("initial punch allowed");
    let snap = c.snapshot();
    let waiter = std::thread::spawn(move || start_backup("starve-waiter", &snap));

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while waiting_backups_for(uuid) == 0 {
        assert!(std::time::Instant::now() < deadline, "waiter never registered in waiting_backups");
        std::thread::yield_now();
    }
    // New punches for this DB must yield while a backup is waiting; other DBs stay unaffected.
    assert!(try_begin_punch(uuid).is_none());
    assert!(try_begin_punch(other_uuid).is_some());

    drop(punch_guard);
    let entry = waiter.join().unwrap();
    assert_eq!(entry.label, "starve-waiter");
    assert_eq!(waiting_backups_for(uuid), 0);
    assert!(is_backup_active_for(uuid));
    assert!(try_begin_punch(uuid).is_none());
    stop_backup("starve-waiter");
    assert!(try_begin_punch(uuid).is_some());
}
