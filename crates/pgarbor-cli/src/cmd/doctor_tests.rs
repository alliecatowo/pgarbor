use super::*;
use std::sync::atomic::{AtomicU32, Ordering};

fn temp_dir() -> PathBuf {
    // The clock is too coarse to separate parallel tests; the counter does that.
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let path = std::env::temp_dir().join(format!("pgarbor-doctor-{}-{}-{}", std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0),
        NEXT.fetch_add(1, Ordering::Relaxed)));
    fs::create_dir(&path).expect("create isolated test directory");
    path
}

#[test]
fn leftover_compact_file_is_warning() {
    let dir = temp_dir();
    let db = dir.join("sample.pga");
    fs::write(dir.join("sample.pga.compact-tmp"), b"interrupted").expect("write fixture");
    let result = leftovers_check(&db);
    assert_eq!(result.status, "warn");
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn garbage_file_is_reported_as_corrupt() {
    let dir = temp_dir();
    let db = dir.join("garbage.pga");
    fs::write(&db, b"not a PGArbor file").expect("write fixture");
    let result = superblock_check(&db);
    assert_eq!(result.status, "fail");
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn format_check_lines_colors_statuses_only_when_enabled() {
    assert_eq!(format_check_lines(&check("file", "ok", "fine", None), false), vec!["[ok] file: fine"]);
    assert_eq!(format_check_lines(&check("file", "ok", "fine", None), true), vec!["[\x1b[32mok\x1b[0m] file: fine"]);
    assert_eq!(format_check_lines(&check("dir", "warn", "ro", Some("chmod")), true), vec!["[\x1b[33mwarn\x1b[0m] dir: ro", "  \x1b[01;36mhint\x1b[0m: chmod"]);
    assert_eq!(format_check_lines(&check("sb", "fail", "bad", None), true), vec!["[\x1b[31mFAIL\x1b[0m] sb: bad"]);
    assert_eq!(format_check_lines(&check("fs", "skip", "n/a", None), true), vec!["[\x1b[2mskip\x1b[0m] fs: n/a"]);
    assert_eq!(format_check_lines(&check("dir", "warn", "ro", Some("chmod")), false), vec!["[warn] dir: ro", "  hint: chmod"]);
}

#[test]
fn fix_cleans_unlocked_leftovers_and_skips_locked_files() {
    let dir = temp_dir();
    let db = dir.join("fix.pga");
    fs::write(&db, b"not-opened").expect("write db");
    let compact_tmp = dir.join("fix.pga.compact-tmp");
    let export_tmp = dir.join("fix.pga.export-tmp");
    fs::write(&compact_tmp, b"tmp1").expect("write compact-tmp");
    fs::write(&export_tmp, b"tmp2").expect("write export-tmp");

    let mut actions = Vec::new();
    cleanup_leftovers(&db, &mut actions);
    assert!(!compact_tmp.exists());
    assert!(!export_tmp.exists());
    assert_eq!(actions.iter().filter(|a| a.status == "fixed").count(), 2);

    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        let locked_tmp = dir.join("fix.pga.compact-tmp");
        fs::write(&locked_tmp, b"active").expect("write active tmp");
        let file = OpenOptions::new().read(true).write(true).open(&locked_tmp).expect("open tmp");
        // SAFETY: `file` is an open `File` kept alive until `drop(file)` below, so `as_raw_fd()`
        // yields a valid descriptor; `flock` takes integer arguments and touches no user memory.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        assert_eq!(rc, 0, "flock failed");
        let mut actions2 = Vec::new();
        cleanup_leftovers(&db, &mut actions2);
        assert!(locked_tmp.exists(), "locked temp file must not be deleted");
        assert!(actions2.iter().any(|a| a.status == "skip"));
        drop(file);
    }

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn fix_cleans_dead_pid_registry_and_pid_file_but_keeps_live() {
    let dir = temp_dir();
    let db = dir.join("reg.pga");
    fs::write(&db, b"").expect("write db");
    let dead_pid = u32::MAX - 1;

    let dead_info = ServeInfo {
        format: crate::serve_registry::INFO_FORMAT.to_string(),
        pid: dead_pid,
        db_path: fs::canonicalize(&db).expect("canon").display().to_string(),
        db_uuid: "u".to_string(),
        started_unix_ms: 1,
        listeners: Vec::new(),
        control: None,
        branch_routing: false,
        auto_branch: false,
    };
    crate::serve_registry::write_info(&db, &dead_info).expect("write dead serve info");
    let pid_path = crate::pid_file::path(&db);
    fs::write(&pid_path, format!("{dead_pid}\n")).expect("write dead pid");

    let mut actions = Vec::new();
    cleanup_stale_serve_registry(&db, &mut actions);
    cleanup_stale_pid_file(&db, &mut actions);
    assert!(!crate::serve_registry::info_path(&db).exists());
    assert!(!pid_path.exists());
    assert_eq!(actions.iter().filter(|a| a.status == "fixed").count(), 2);

    // Live PID must never be removed.
    let live_info = ServeInfo { pid: std::process::id(), ..dead_info };
    crate::serve_registry::write_info(&db, &live_info).expect("write live serve info");
    fs::write(&pid_path, format!("{}\n", std::process::id())).expect("write live pid");
    let mut live_actions = Vec::new();
    cleanup_stale_serve_registry(&db, &mut live_actions);
    cleanup_stale_pid_file(&db, &mut live_actions);
    assert!(crate::serve_registry::info_path(&db).exists());
    assert!(pid_path.exists());
    assert!(live_actions.iter().all(|a| a.status == "skip"));

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn wal_check_reports_absent_clean_pending_and_corrupt_sidecars() {
    use pgarbor_storage::wal::{wal_path_for, MicroWal, WalCommitFrame, WalHeader};
    use pgarbor_storage::{OsVfs, SyncMode};
    use std::sync::Arc;

    let dir = temp_dir();
    let db_path = dir.join("wal.pga");
    let db = pgarbor::Database::open_or_create(&db_path, pgarbor::OpenOptions::default()).expect("create db");
    db.close().expect("close db");
    drop(db);

    // Absent
    let absent = wal_check(&db_path);
    assert_eq!(absent.status, "ok", "{absent:?}");
    assert!(absent.message.contains("no micro-WAL"));

    let container = open_container_readonly(&db_path, VerifyLevel::Roots).expect("open ro");
    let sb = container.superblock();
    drop(container);
    let wal_path = wal_path_for(&db_path);

    // Clean (0 frames)
    let hdr = WalHeader {
        db_uuid: sb.db_uuid,
        page_size: sb.page_size,
        base_commit_seq: sb.commit_seq,
        base_page_generation: 0,
    };
    let mut wal = MicroWal::create(Arc::new(OsVfs), &wal_path, hdr, SyncMode::Off).expect("create wal");
    let clean = wal_check(&db_path);
    assert_eq!(clean.status, "ok", "{clean:?}");
    assert!(clean.message.contains("clean"));

    // Pending frame
    let frame = WalCommitFrame {
        commit_seq: pgarbor_common::CommitSeq(sb.commit_seq.0 + 1),
        directory_root: sb.directory_root,
        page_count: sb.page_count,
        feature_flags: sb.feature_flags,
        pages: Vec::new(),
    };
    wal.append_commit(&frame).expect("append frame");
    drop(wal);
    let pending = wal_check(&db_path);
    assert_eq!(pending.status, "warn", "{pending:?}");
    assert!(pending.message.contains("1 un-checkpointed frame"));

    // Corrupt
    fs::write(&wal_path, b"corrupt-wal").expect("write corrupt wal");
    let corrupt = wal_check(&db_path);
    assert_eq!(corrupt.status, "fail", "{corrupt:?}");

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn doctor_check_serializes_wal_ring_meta_only_when_present() {
    let without = serde_json::to_value(check("wal", "ok", "clean", None)).expect("serialize");
    let obj_without = without.as_object().expect("object");
    for k in ["wal_format", "wal_epoch", "ring_capacity", "head_offset"] {
        assert!(!obj_without.contains_key(k), "unexpected key {k} in {without}");
    }

    let meta = pgarbor_storage::wal::WalRingMeta {
        format: "PGAWAL02",
        wal_epoch: 7,
        ring_capacity: 64 * 1024 * 1024,
        head_offset: 8192,
    };
    let with_meta = check_with_wal_ring("wal", "ok", format!("clean{}", wal_ring_suffix(Some(meta))), None, Some(meta));
    let val = serde_json::to_value(&with_meta).expect("serialize");
    assert_eq!(val["wal_format"], "PGAWAL02");
    assert_eq!(val["wal_epoch"], 7);
    assert_eq!(val["ring_capacity"], 64 * 1024 * 1024);
    assert_eq!(val["head_offset"], 8192);
    assert!(with_meta.message.contains("PGAWAL02"), "{}", with_meta.message);
}

#[test]
fn wal_check_surfaces_pgawal02_ring_meta_when_pending_frames_block_ro_open() {
    use pgarbor_storage::wal::{
        wal_path_for, WalCommitFrame, WalHeader, WalRing, WAL_V2_MIN_RING_BYTES,
    };
    use pgarbor_storage::{OsVfs, SyncMode, WalSyncMethod};
    use std::sync::Arc;

    let dir = temp_dir();
    let db_path = dir.join("wal_v2.pga");
    let db = pgarbor::Database::open_or_create(&db_path, pgarbor::OpenOptions::default())
        .expect("create db");
    db.close().expect("close db");
    drop(db);

    let container = open_container_readonly(&db_path, VerifyLevel::Roots).expect("open ro");
    let sb = container.superblock();
    drop(container);
    let wal_path = wal_path_for(&db_path);

    let hdr = WalHeader {
        db_uuid: sb.db_uuid,
        page_size: sb.page_size,
        base_commit_seq: sb.commit_seq,
        base_page_generation: 0,
    };
    let mut ring = WalRing::create(
        Arc::new(OsVfs),
        &wal_path,
        hdr,
        WAL_V2_MIN_RING_BYTES,
        SyncMode::Off,
        WalSyncMethod::Fdatasync,
    )
    .expect("create PGAWAL02 ring");
    let frame = WalCommitFrame {
        commit_seq: pgarbor_common::CommitSeq(sb.commit_seq.0 + 1),
        directory_root: sb.directory_root,
        page_count: sb.page_count,
        feature_flags: sb.feature_flags,
        pages: Vec::new(),
    };
    ring.append_commit(&frame).expect("append PGAWAL02 frame");
    let expected_meta = ring.ring_meta();
    drop(ring);

    let result = wal_check(&db_path);
    assert_eq!(result.status, "warn", "{result:?}");
    let val = serde_json::to_value(&result).expect("serialize");
    assert_eq!(val["wal_format"], "PGAWAL02", "{val}");
    assert_eq!(val["wal_epoch"], expected_meta.wal_epoch, "{val}");
    assert_eq!(val["ring_capacity"], expected_meta.ring_capacity, "{val}");
    assert_eq!(val["head_offset"], expected_meta.head_offset, "{val}");
    assert!(result.message.contains("PGAWAL02"), "{}", result.message);

    #[cfg(unix)]
    {
        let link_path = dir.join("wal_link.wal");
        std::os::unix::fs::symlink(&wal_path, &link_path).expect("symlink");
        assert!(
            crate::open::inspect_wal_ring_meta_readonly(&link_path).is_none(),
            "inspect_wal_ring_meta_readonly must refuse symlinks via O_NOFOLLOW"
        );
    }

    let _ = fs::remove_dir_all(dir);
}
