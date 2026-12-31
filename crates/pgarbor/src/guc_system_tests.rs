use super::*;

#[test]
fn auto_conf_escape_roundtrip() {
    let entries = vec![
        ("work_mem".to_string(), "64MB".to_string()),
        ("application_name".to_string(), "it's a\\test\nline".to_string()),
    ];
    let text = format_auto_conf(&entries);
    assert!(text.starts_with(AUTO_CONF_HEADER));
    let parsed = parse_auto_conf_entries(&text).expect("parse");
    assert_eq!(parsed, entries);
}

#[test]
fn validate_rejects_internal_and_disallowed() {
    assert_eq!(validate_alter_system_param("server_version").unwrap_err().sqlstate.code(), "55P02");
    assert_eq!(validate_alter_system_param("data_directory").unwrap_err().sqlstate.code(), "55P02");
    assert_eq!(validate_alter_system_param("allow_alter_system").unwrap_err().sqlstate.code(), "55P02");
    assert_eq!(validate_alter_system_param("work_mem").unwrap(), "work_mem");
    assert_eq!(validate_alter_system_param("max_connections").unwrap(), "max_connections");
}

#[test]
fn reload_tracks_pending_restart_and_precedence() {
    let state = SystemConfigState::new(
        vec![("work_mem".into(), "4MB".into()), ("max_connections".into(), "100".into())],
        vec![],
        vec![("statement_timeout".into(), "5s".into())],
    );
    let report = state
        .reload(
            vec![("work_mem".into(), "16MB".into()), ("max_connections".into(), "200".into())],
            vec![("work_mem".into(), "32MB".into())],
        )
        .expect("reload");
    assert_eq!(report.generation, 2);
    assert!(report.applied.iter().any(|(k, v)| k == "work_mem" && v == "32MB"));
    assert!(report.pending_restart.iter().any(|(k, v)| k == "max_connections" && v == "200"));
    assert!(state.is_restart_pending("max_connections"));
    let eff = state.effective();
    assert!(eff.iter().any(|(k, v)| k == "max_connections" && v == "100"));
    assert!(eff.iter().any(|(k, v)| k == "statement_timeout" && v == "5s"));
}

#[test]
fn alter_system_wal_sync_method_reloads_live() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use pgarbor_storage::WalSyncMethod;

    let db = Database::in_memory().expect("in_memory db");
    assert_eq!(db.engine().wal_sync_method(), WalSyncMethod::Fdatasync);

    let hooks = Arc::new(AtomicUsize::new(0));
    let hooks_cb = Arc::clone(&hooks);
    db.on_config_reload(move || {
        hooks_cb.fetch_add(1, Ordering::Relaxed);
        Ok(())
    });

    let mut s = db.session("main", crate::types::SessionOptions::default()).expect("session");
    s.simple_query("ALTER SYSTEM SET wal_sync_method = 'fsync_writethrough'").expect("alter system");
    s.simple_query("SELECT pg_reload_conf()").expect("pg_reload_conf");
    assert_eq!(db.engine().wal_sync_method(), WalSyncMethod::FsyncWritethrough);
    assert_eq!(hooks.load(Ordering::Relaxed), 1);

    s.simple_query("ALTER SYSTEM SET wal_sync_method = 'fsync'").expect("alter system fsync");
    #[cfg(not(target_arch = "wasm32"))]
    reload_database_config(&db, None).expect("reload_database_config");
    #[cfg(target_arch = "wasm32")]
    reload_database_config(&db).expect("reload_database_config");
    assert_eq!(db.engine().wal_sync_method(), WalSyncMethod::Fsync);
    assert_eq!(hooks.load(Ordering::Relaxed), 2);

    // ALTER SYSTEM RESET restores the open-time default.
    s.simple_query("ALTER SYSTEM RESET wal_sync_method").expect("reset wal_sync_method");
    s.simple_query("SELECT pg_reload_conf()").expect("pg_reload_conf after reset");
    assert_eq!(db.engine().wal_sync_method(), WalSyncMethod::Fdatasync);

    // ALTER SYSTEM RESET ALL also restores the open-time default.
    s.simple_query("ALTER SYSTEM SET wal_sync_method = 'fsync'").expect("alter system fsync 2");
    s.simple_query("SELECT pg_reload_conf()").expect("pg_reload_conf fsync 2");
    assert_eq!(db.engine().wal_sync_method(), WalSyncMethod::Fsync);
    s.simple_query("ALTER SYSTEM RESET ALL").expect("reset all");
    s.simple_query("SELECT pg_reload_conf()").expect("pg_reload_conf reset all");
    assert_eq!(db.engine().wal_sync_method(), WalSyncMethod::Fdatasync);
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn malformed_auto_conf_wal_sync_method_does_not_poison_live_config() {
    use pgarbor_storage::WalSyncMethod;

    let db = Database::in_memory().expect("in_memory db");
    let mut s = db.session("main", crate::types::SessionOptions::default()).expect("session");
    s.simple_query("ALTER SYSTEM SET wal_sync_method = 'fsync'").expect("set fsync");
    s.simple_query("SELECT pg_reload_conf()").expect("reload fsync");
    assert_eq!(db.engine().wal_sync_method(), WalSyncMethod::Fsync);

    let guard = TempDirGuard::new("pgarbor-autoconf-malformed");
    let path = guard.path().join("postgresql.auto.conf");
    let bad = format_auto_conf(&[("wal_sync_method".to_string(), "bogus_method".to_string())]);
    std::fs::write(&path, bad).expect("write bad auto.conf");

    let err = reload_database_config(&db, Some(&path)).expect_err("must reject invalid wal_sync_method");
    assert_eq!(err.sqlstate.code(), "22023");
    // Live engine and stored auto_conf remain untouched.
    assert_eq!(db.engine().wal_sync_method(), WalSyncMethod::Fsync);
    let stored = db.engine().branches().auto_conf().expect("auto_conf");
    assert!(stored.iter().any(|(k, v)| k == "wal_sync_method" && v == "fsync"));
}

#[test]
fn reload_server_settings_atomic_is_single_read_and_clears_reset_wal_sync_method() {
    use pgarbor_storage::WalSyncMethod;

    let db = Database::in_memory().expect("in_memory db");
    assert_eq!(db.engine().wal_sync_method(), WalSyncMethod::Fdatasync);

    db.engine()
        .branches()
        .alter_auto_conf(|s| {
            s.push(("work_mem".to_string(), "16MB".to_string()));
            s.push(("wal_sync_method".to_string(), "fsync".to_string()));
        })
        .expect("seed auto_conf");
    reload_server_settings_atomic(&db).expect("valid reload");
    assert_eq!(db.engine().wal_sync_method(), WalSyncMethod::Fsync);
    let ok_loaded = db.inner.server.current();
    assert!(ok_loaded.entries.iter().any(|(k, v)| k == "work_mem" && v == "16MB"));

    // Inject an invalid wal_sync_method directly into stored auto_conf: reload must fail
    // without installing the invalid snapshot or changing the live wal_sync_method.
    db.engine()
        .branches()
        .alter_auto_conf(|s| {
            s.clear();
            s.push(("work_mem".to_string(), "32MB".to_string()));
            s.push(("wal_sync_method".to_string(), "bogus".to_string()));
        })
        .expect("poison auto_conf");
    let err = reload_server_settings_atomic(&db).expect_err("invalid wal_sync_method");
    assert_eq!(err.sqlstate.code(), "22023");
    assert_eq!(db.engine().wal_sync_method(), WalSyncMethod::Fsync);
    assert!(db.inner.server.current().entries.iter().any(|(k, v)| k == "work_mem" && v == "16MB"));
    assert!(!db.inner.server.current().entries.iter().any(|(k, v)| k == "work_mem" && v == "32MB"));

    // Removing wal_sync_method (ALTER SYSTEM RESET) clears the stale engine value back to default.
    db.engine()
        .branches()
        .alter_auto_conf(|s| {
            s.clear();
            s.push(("work_mem".to_string(), "32MB".to_string()));
        })
        .expect("reset wal_sync_method in auto_conf");
    reload_server_settings_atomic(&db).expect("reset reload");
    assert_eq!(db.engine().wal_sync_method(), WalSyncMethod::Fdatasync);
    assert!(db.inner.server.current().entries.iter().any(|(k, v)| k == "work_mem" && v == "32MB"));
}

#[cfg(not(target_arch = "wasm32"))]
struct TempDirGuard(PathBuf);

#[cfg(not(target_arch = "wasm32"))]
impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::{SystemTime, UNIX_EPOCH};
        static NEXT_ID: AtomicUsize = AtomicUsize::new(0);
        let pid = pgarbor_common::time::process_id();
        loop {
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let dir = std::env::temp_dir().join(format!("{prefix}-{pid}-{nanos}-{id}"));
            match std::fs::create_dir(&dir) {
                Ok(()) => return Self(dir),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("create temp dir {}: {e}", dir.display()),
            }
        }
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn missing_or_unlinked_auto_conf_preserves_stored_settings() {
    use pgarbor_storage::WalSyncMethod;

    let db = Database::in_memory().expect("in_memory db");
    let guard = TempDirGuard::new("pgarbor-autoconf-missing");
    let path = guard.path().join("postgresql.auto.conf");
    let conf = format_auto_conf(&[
        ("work_mem".to_string(), "32MB".to_string()),
        ("wal_sync_method".to_string(), "fsync".to_string()),
    ]);
    std::fs::write(&path, conf).expect("write auto.conf");

    reload_database_config(&db, Some(&path)).expect("initial reload");
    assert_eq!(db.engine().wal_sync_method(), WalSyncMethod::Fsync);
    assert!(db.inner.server.current().entries.iter().any(|(k, v)| k == "work_mem" && v == "32MB"));

    // Unlink the file externally and reload again: stored auto_conf and live settings must persist.
    std::fs::remove_file(&path).expect("unlink auto.conf");
    assert_eq!(read_auto_conf_file_if_present(&path).expect("read if present"), None);
    assert!(read_auto_conf_file(&path).expect("read empty").is_empty());
    reload_database_config(&db, Some(&path)).expect("reload after unlink");
    assert_eq!(db.engine().wal_sync_method(), WalSyncMethod::Fsync);
    assert!(db.inner.server.current().entries.iter().any(|(k, v)| k == "work_mem" && v == "32MB"));
    let stored = db.engine().branches().auto_conf().expect("stored auto_conf");
    assert!(stored.iter().any(|(k, v)| k == "work_mem" && v == "32MB"));
    assert!(stored.iter().any(|(k, v)| k == "wal_sync_method" && v == "fsync"));

    // A path that never existed must also leave stored auto_conf intact.
    let never_existed = guard.path().join("does-not-exist.auto.conf");
    reload_database_config(&db, Some(&never_existed)).expect("reload with nonexistent path");
    assert_eq!(db.engine().wal_sync_method(), WalSyncMethod::Fsync);
    let stored_after = db.engine().branches().auto_conf().expect("stored auto_conf after");
    assert!(stored_after.iter().any(|(k, v)| k == "work_mem" && v == "32MB"));
    assert!(stored_after.iter().any(|(k, v)| k == "wal_sync_method" && v == "fsync"));
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn non_not_found_auto_conf_io_error_propagates_without_poisoning_state() {
    use pgarbor_storage::WalSyncMethod;

    let db = Database::in_memory().expect("in_memory db");
    let guard = TempDirGuard::new("pgarbor-autoconf-ioerr");
    let path = guard.path().join("postgresql.auto.conf");
    let conf = format_auto_conf(&[
        ("work_mem".to_string(), "32MB".to_string()),
        ("wal_sync_method".to_string(), "fsync".to_string()),
    ]);
    std::fs::write(&path, conf).expect("write auto.conf");
    reload_database_config(&db, Some(&path)).expect("initial reload");
    assert_eq!(db.engine().wal_sync_method(), WalSyncMethod::Fsync);

    // Passing a directory produces a non-NotFound I/O error that must propagate.
    let read_err = read_auto_conf_file_if_present(guard.path()).expect_err("directory read must fail");
    assert!(read_err.message.contains("read postgresql.auto.conf"), "unexpected error: {}", read_err.message);
    let reload_err = reload_database_config(&db, Some(guard.path())).expect_err("reload from directory must fail");
    assert!(reload_err.message.contains("read postgresql.auto.conf"), "unexpected error: {}", reload_err.message);

    // Stored auto_conf and live settings must remain untouched.
    assert_eq!(db.engine().wal_sync_method(), WalSyncMethod::Fsync);
    assert!(db.inner.server.current().entries.iter().any(|(k, v)| k == "work_mem" && v == "32MB"));
    let stored = db.engine().branches().auto_conf().expect("stored auto_conf");
    assert!(stored.iter().any(|(k, v)| k == "work_mem" && v == "32MB"));
    assert!(stored.iter().any(|(k, v)| k == "wal_sync_method" && v == "fsync"));
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn concurrent_reloads_keep_work_mem_and_wal_sync_method_coherent() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Barrier};
    use std::thread;
    use pgarbor_storage::WalSyncMethod;

    fn check_coherent(db: &Database) -> (bool, bool) {
        let entries = db.inner.server.current().entries;
        let work_mem = entries.iter().rev().find(|(k, _)| k == "work_mem").map(|(_, v)| v.as_str());
        let method = db.engine().wal_sync_method();
        let stored = db.engine().branches().auto_conf().expect("stored auto_conf");
        let stored_work_mem =
            stored.iter().rev().find(|(k, _)| k == "work_mem").map(|(_, v)| v.as_str());
        let stored_method =
            stored.iter().rev().find(|(k, _)| k == "wal_sync_method").map(|(_, v)| v.as_str());

        let pair_a = (work_mem == Some("16MB"))
            && (method == WalSyncMethod::Fsync)
            && (stored_work_mem == Some("16MB"))
            && (stored_method == Some("fsync"));
        let pair_b = (work_mem == Some("64MB"))
            && (method == WalSyncMethod::Fdatasync)
            && (stored_work_mem == Some("64MB"))
            && (stored_method == Some("fdatasync"));
        assert!(
            pair_a || pair_b,
            "incoherent reload state: work_mem={work_mem:?}, method={method:?}, stored={stored:?}"
        );
        (pair_a, pair_b)
    }

    fn record_coherent(db: &Database, seen: &(AtomicBool, AtomicBool)) {
        let (pair_a, pair_b) = check_coherent(db);
        if pair_a {
            seen.0.store(true, Ordering::Relaxed);
        }
        if pair_b {
            seen.1.store(true, Ordering::Relaxed);
        }
    }

    let db = Arc::new(Database::in_memory().expect("in_memory db"));
    let guard = TempDirGuard::new("pgarbor-reload-race");
    let path_a = Arc::new(guard.path().join("a.auto.conf"));
    let path_b = Arc::new(guard.path().join("b.auto.conf"));
    let conf_a = format_auto_conf(&[
        ("work_mem".to_string(), "16MB".to_string()),
        ("wal_sync_method".to_string(), "fsync".to_string()),
    ]);
    let conf_b = format_auto_conf(&[
        ("work_mem".to_string(), "64MB".to_string()),
        ("wal_sync_method".to_string(), "fdatasync".to_string()),
    ]);
    std::fs::write(path_a.as_ref(), conf_a).expect("write conf_a");
    std::fs::write(path_b.as_ref(), conf_b).expect("write conf_b");

    // Seed with pair A so every intermediate and final state must be A or B.
    reload_database_config(&db, Some(path_a.as_ref())).expect("seed reload");

    const ITERS: usize = 40;
    let barrier = Arc::new(Barrier::new(4));
    let seen = Arc::new((AtomicBool::new(false), AtomicBool::new(false)));
    let mut handles = Vec::new();

    // Thread 1: alternates file A and file B through `reload_database_config`.
    {
        let db = Arc::clone(&db);
        let path_a = Arc::clone(&path_a);
        let path_b = Arc::clone(&path_b);
        let barrier = Arc::clone(&barrier);
        let seen = Arc::clone(&seen);
        handles.push(thread::spawn(move || -> Result<()> {
            barrier.wait();
            for i in 0..ITERS {
                let path = if i % 2 == 0 { path_a.as_ref() } else { path_b.as_ref() };
                reload_database_config(&db, Some(path))?;
                db.inner.server.with_reload_lock(|| record_coherent(&db, &seen));
            }
            Ok(())
        }));
    }

    // Thread 2: alternates file B and file A through `reload_database_config`.
    {
        let db = Arc::clone(&db);
        let path_a = Arc::clone(&path_a);
        let path_b = Arc::clone(&path_b);
        let barrier = Arc::clone(&barrier);
        let seen = Arc::clone(&seen);
        handles.push(thread::spawn(move || -> Result<()> {
            barrier.wait();
            for i in 0..ITERS {
                let path = if i % 2 == 0 { path_b.as_ref() } else { path_a.as_ref() };
                reload_database_config(&db, Some(path))?;
                db.inner.server.with_reload_lock(|| record_coherent(&db, &seen));
            }
            Ok(())
        }));
    }

    // Thread 3: repeatedly calls `reload_server_settings_atomic`.
    {
        let db = Arc::clone(&db);
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || -> Result<()> {
            barrier.wait();
            for _ in 0..ITERS {
                reload_server_settings_atomic(&db)?;
            }
            Ok(())
        }));
    }

    // Thread 4: observes stored + live state under `reload_lock` mid-race.
    {
        let db = Arc::clone(&db);
        let barrier = Arc::clone(&barrier);
        let seen = Arc::clone(&seen);
        handles.push(thread::spawn(move || -> Result<()> {
            barrier.wait();
            for _ in 0..ITERS {
                db.inner.server.with_reload_lock(|| record_coherent(&db, &seen));
            }
            Ok(())
        }));
    }

    let results: Vec<_> = handles.into_iter().map(|h| h.join().expect("thread join")).collect();
    for res in results {
        res.expect("reload must succeed without error");
    }
    let _ = check_coherent(&db);
    let saw_a = seen.0.load(Ordering::Relaxed);
    let saw_b = seen.1.load(Ordering::Relaxed);
    assert!(
        saw_a && saw_b,
        "expected both pair_a and pair_b to be observed during reload race (saw_a={saw_a}, saw_b={saw_b})"
    );
}

#[test]
fn alter_system_checkpointer_and_pred_lock_gucs_reload_live() {
    use pgarbor_core::checkpointer_config::CheckpointerSettings;

    let db = Database::in_memory().expect("in_memory db");
    assert_eq!(db.engine().checkpointer_settings(), CheckpointerSettings::default());
    assert_eq!(db.engine().ssi().pred_lock_limits(), (-2, 2));

    let mut s = db.session("main", crate::types::SessionOptions::default()).expect("session");
    for stmt in [
        "ALTER SYSTEM SET checkpoint_timeout = '10min'",
        "ALTER SYSTEM SET checkpoint_warning = '45s'",
        "ALTER SYSTEM SET checkpoint_completion_target = 0.7",
        "ALTER SYSTEM SET wal_writer_delay = '50ms'",
        "ALTER SYSTEM SET bgwriter_delay = '120ms'",
        "ALTER SYSTEM SET max_wal_size = '2GB'",
        "ALTER SYSTEM SET min_wal_size = '160MB'",
        "ALTER SYSTEM SET max_pred_locks_per_relation = 16",
        "ALTER SYSTEM SET max_pred_locks_per_page = 8",
    ] {
        s.simple_query(stmt).expect(stmt);
    }
    s.simple_query("SELECT pg_reload_conf()").expect("reload");

    let cfg = db.engine().checkpointer_settings();
    assert_eq!(cfg.checkpoint_timeout_s, 600);
    assert_eq!(cfg.checkpoint_warning_s, 45);
    assert!((cfg.checkpoint_completion_target - 0.7).abs() < 1e-9);
    assert_eq!(cfg.wal_writer_delay_ms, 50);
    assert_eq!(cfg.bgwriter_delay_ms, 120);
    assert_eq!(cfg.max_wal_size_mb, 2048);
    assert_eq!(cfg.min_wal_size_mb, 160);
    assert_eq!(db.engine().ssi().pred_lock_limits(), (16, 8));
    assert_eq!(db.engine().ssi().hull_collapse_limit(), 16);

    // Invalid entry in stored auto_conf rejects reload without mutating live settings.
    db.engine()
        .branches()
        .alter_auto_conf(|entries| entries.push(("checkpoint_timeout".into(), "5s".into())))
        .expect("poison auto_conf");
    let err = reload_server_settings_atomic(&db).expect_err("out-of-range checkpoint_timeout");
    assert_eq!(err.sqlstate.code(), "22023");
    assert_eq!(db.engine().checkpointer_settings().checkpoint_timeout_s, 600);

    // RESET ALL restores PG defaults.
    s.simple_query("ALTER SYSTEM RESET ALL").expect("reset all");
    s.simple_query("SELECT pg_reload_conf()").expect("reload reset");
    assert_eq!(db.engine().checkpointer_settings(), CheckpointerSettings::default());
    assert_eq!(db.engine().ssi().pred_lock_limits(), (-2, 2));
}

#[test]
fn alter_system_flush_after_and_bgwriter_lru_gucs_reload_live() {
    use pgarbor_core::checkpointer_config::CheckpointerSettings;

    let db = Database::in_memory().expect("in_memory db");
    let mut s = db.session("main", crate::types::SessionOptions::default()).expect("session");
    for stmt in [
        "ALTER SYSTEM SET bgwriter_flush_after = '128kB'",
        "ALTER SYSTEM SET bgwriter_lru_maxpages = 250",
        "ALTER SYSTEM SET bgwriter_lru_multiplier = 3.5",
        "ALTER SYSTEM SET checkpoint_flush_after = '64kB'",
        "ALTER SYSTEM SET wal_writer_flush_after = '2MB'",
    ] {
        s.simple_query(stmt).expect(stmt);
    }
    s.simple_query("SELECT pg_reload_conf()").expect("reload");

    let cfg = db.engine().checkpointer_settings();
    assert_eq!(cfg.bgwriter_flush_after_blocks, 16);
    assert_eq!(cfg.bgwriter_lru_maxpages, 250);
    assert!((cfg.bgwriter_lru_multiplier - 3.5).abs() < 1e-9);
    assert_eq!(cfg.checkpoint_flush_after_blocks, 8);
    assert_eq!(cfg.wal_writer_flush_after_blocks, 256);

    db.engine()
        .branches()
        .alter_auto_conf(|entries| entries.push(("bgwriter_flush_after".into(), "4MB".into())))
        .expect("poison bgwriter_flush_after");
    let err = reload_server_settings_atomic(&db).expect_err("out-of-range bgwriter_flush_after");
    assert_eq!(err.sqlstate.code(), "22023");
    assert_eq!(db.engine().checkpointer_settings().bgwriter_flush_after_blocks, 16);

    s.simple_query("ALTER SYSTEM RESET ALL").expect("reset all");
    s.simple_query("SELECT pg_reload_conf()").expect("reload reset");
    assert_eq!(db.engine().checkpointer_settings(), CheckpointerSettings::default());
}

#[test]
fn postmaster_lock_and_notify_gucs_apply_only_at_startup() {
    use std::sync::Arc;
    use crate::types::{MemVfs, OpenOptions, SyncMode, Vfs};

    let vfs: Arc<dyn Vfs> = Arc::new(MemVfs::new());
    let opts = OpenOptions {
        vfs: Some(vfs),
        sync: SyncMode::Off,
        settings: vec![
            ("max_pred_locks_per_transaction".into(), "128".into()),
            ("max_locks_per_transaction".into(), "96".into()),
            ("max_notify_queue_pages".into(), "512".into()),
        ],
        ..OpenOptions::default()
    };
    let db = Database::create("/t/wave90c.pga", opts).expect("create db");
    assert_eq!(db.engine().ssi().max_pred_locks_per_transaction(), 128);
    assert_eq!(db.engine().locks().max_locks_per_transaction(), 96);
    assert_eq!(db.notify_hub().max_queue_pages(), 512);

    let mut s = db.session("main", crate::types::SessionOptions::default()).expect("session");
    db.engine()
        .branches()
        .alter_auto_conf(|entries| {
            entries.push(("max_pred_locks_per_transaction".into(), "256".into()));
            entries.push(("max_locks_per_transaction".into(), "160".into()));
            entries.push(("max_notify_queue_pages".into(), "1024".into()));
        })
        .expect("seed auto_conf");
    s.simple_query("SELECT pg_reload_conf()").expect("reload");

    // Postmaster GUCs stay at startup values across SIGHUP reload.
    assert_eq!(db.engine().ssi().max_pred_locks_per_transaction(), 128);
    assert_eq!(db.engine().locks().max_locks_per_transaction(), 96);
    assert_eq!(db.notify_hub().max_queue_pages(), 512);
    let vfs_reopen = db.options().vfs.clone();
    drop(s);
    db.close().expect("close");
    drop(db);
    let db2 = Database::open(
        "/t/wave90c.pga",
        OpenOptions { vfs: vfs_reopen, sync: SyncMode::Off, ..OpenOptions::default() },
    )
    .expect("reopen db");
    assert_eq!(db2.engine().ssi().max_pred_locks_per_transaction(), 256);
    assert_eq!(db2.engine().locks().max_locks_per_transaction(), 160);
    assert_eq!(db2.notify_hub().max_queue_pages(), 1024);
}

#[test]
fn engine_preset_gucs_match_oracle_and_reject_alter_system() {
    use crate::guc::EnginePresetGucs;

    let table = GucTable::new(true);
    let presets = table.engine_presets().expect("engine presets");
    assert_eq!(
        presets,
        EnginePresetGucs { block_size: 8192, max_function_args: 100, debug_assertions: false }
    );
    assert_eq!(table.show("debug_assertions").expect("show"), "off");
    for name in ["block_size", "debug_assertions", "max_function_args"] {
        assert_eq!(validate_alter_system_param(name).unwrap_err().sqlstate.code(), "55P02");
    }
}

#[test]
fn alter_system_wal_integrity_and_backend_flush_gucs_reload_live() {
    use pgarbor_storage::{WalCompression, WalSettings};

    let db = Database::in_memory().expect("in_memory db");
    assert_eq!(db.engine().checkpointer_settings().backend_flush_after_blocks, 0);
    assert_eq!(db.engine().wal_settings(), WalSettings::default());
    assert!(db.engine().wal_settings().is_strict_integrity());

    let mut s = db.session("main", crate::types::SessionOptions::default()).expect("session");
    for stmt in [
        "ALTER SYSTEM SET backend_flush_after = '64kB'",
        "ALTER SYSTEM SET wal_init_zero = off",
        "ALTER SYSTEM SET wal_compression = 'on'",
        "ALTER SYSTEM SET wal_recycle = off",
        "ALTER SYSTEM SET ignore_checksum_failure = on",
        "ALTER SYSTEM SET zero_damaged_pages = on",
    ] {
        s.simple_query(stmt).expect(stmt);
    }
    s.simple_query("SELECT pg_reload_conf()").expect("reload");

    assert_eq!(db.engine().checkpointer_settings().backend_flush_after_blocks, 8);
    let w = db.engine().wal_settings();
    assert!(!w.wal_init_zero);
    assert_eq!(w.wal_compression, WalCompression::Pglz);
    assert!(!w.wal_recycle);
    assert!(w.ignore_checksum_failure);
    assert!(w.zero_damaged_pages);
    assert!(!w.is_strict_integrity());

    s.simple_query("ALTER SYSTEM SET wal_compression = 'zstd'").expect("zstd");
    s.simple_query("SELECT pg_reload_conf()").expect("reload zstd");
    assert_eq!(db.engine().wal_settings().wal_compression, WalCompression::Zstd);

    // Invalid value in auto_conf rejects reload without mutating live settings.
    for (k, v) in [
        ("wal_compression", "gzip"),
        ("backend_flush_after", "4MB"),
        ("ignore_checksum_failure", "maybe"),
    ] {
        db.engine()
            .branches()
            .alter_auto_conf(|entries| entries.push((k.into(), v.into())))
            .expect("poison auto_conf");
        let err = reload_server_settings_atomic(&db).expect_err(k);
        assert_eq!(err.sqlstate.code(), "22023");
        assert_eq!(db.engine().wal_settings().wal_compression, WalCompression::Zstd);
        assert_eq!(db.engine().checkpointer_settings().backend_flush_after_blocks, 8);
        assert!(db.engine().wal_settings().ignore_checksum_failure);
        db.engine()
            .branches()
            .alter_auto_conf(|entries| entries.retain(|(ek, ev)| !(ek == k && ev == v)))
            .expect("clean auto_conf");
    }

    s.simple_query("ALTER SYSTEM RESET ALL").expect("reset all");
    s.simple_query("SELECT pg_reload_conf()").expect("reload reset");
    assert_eq!(db.engine().checkpointer_settings().backend_flush_after_blocks, 0);
    assert_eq!(db.engine().wal_settings(), WalSettings::default());
    assert!(db.engine().wal_settings().is_strict_integrity());
}

#[test]
fn postmaster_buffer_and_wal_gucs_apply_only_at_startup() {
    use std::sync::Arc;
    use crate::types::{MemVfs, OpenOptions, SyncMode, Vfs};

    let vfs: Arc<dyn Vfs> = Arc::new(MemVfs::new());
    let opts = OpenOptions {
        vfs: Some(vfs),
        sync: SyncMode::Off,
        settings: vec![
            ("notify_buffers".into(), "32".into()),
            ("serializable_buffers".into(), "64".into()),
            ("wal_buffers".into(), "256".into()),
            ("wal_decode_buffer_size".into(), "1MB".into()),
            ("max_files_per_process".into(), "2048".into()),
        ],
        ..OpenOptions::default()
    };
    let db = Database::create("/t/wave91c.pga", opts).expect("create db");
    assert_eq!(db.notify_hub().notify_buffers(), 32);
    assert_eq!(db.notify_hub().notify_buffer_bytes(), 32 * 8192);
    assert_eq!(db.engine().ssi().serializable_buffers(), 64);
    assert_eq!(db.engine().ssi().serializable_buffer_bytes(), 64 * 8192);
    let w = db.engine().wal_settings();
    assert_eq!(w.wal_buffers_blocks, 256);
    assert_eq!(w.wal_decode_buffer_size_bytes, 1_048_576);
    assert_eq!(w.max_files_per_process, 2048);

    let mut s = db.session("main", crate::types::SessionOptions::default()).expect("session");
    db.engine()
        .branches()
        .alter_auto_conf(|entries| {
            entries.push(("notify_buffers".into(), "64".into()));
            entries.push(("serializable_buffers".into(), "128".into()));
            entries.push(("wal_buffers".into(), "-1".into()));
            entries.push(("wal_decode_buffer_size".into(), "2MB".into()));
            entries.push(("max_files_per_process".into(), "4096".into()));
        })
        .expect("seed auto_conf");
    s.simple_query("SELECT pg_reload_conf()").expect("reload");

    // Postmaster GUCs stay at startup values across SIGHUP reload.
    assert_eq!(db.notify_hub().notify_buffers(), 32);
    assert_eq!(db.engine().ssi().serializable_buffers(), 64);
    assert_eq!(db.engine().wal_settings().wal_buffers_blocks, 256);
    assert_eq!(db.engine().wal_settings().wal_decode_buffer_size_bytes, 1_048_576);
    assert_eq!(db.engine().wal_settings().max_files_per_process, 2048);

    let vfs_reopen = db.options().vfs.clone();
    drop(s);
    db.close().expect("close");
    drop(db);
    let db2 = Database::open(
        "/t/wave91c.pga",
        OpenOptions { vfs: vfs_reopen, sync: SyncMode::Off, ..OpenOptions::default() },
    )
    .expect("reopen db");
    assert_eq!(db2.notify_hub().notify_buffers(), 64);
    assert_eq!(db2.engine().ssi().serializable_buffers(), 128);
    let w2 = db2.engine().wal_settings();
    assert_eq!(w2.wal_buffers_blocks, -1);
    assert_eq!(w2.effective_wal_buffers_blocks(16_384), 512);
    assert_eq!(w2.wal_decode_buffer_size_bytes, 2_097_152);
    assert_eq!(w2.max_files_per_process, 4096);
}

#[test]
fn alter_system_io_and_developer_gucs_reload_live() {
    use pgarbor_storage::IoSettings;
    let db = Database::in_memory().expect("in_memory db");
    assert_eq!(db.engine().io_settings(), IoSettings::default());
    let mut s = db.session("main", crate::types::SessionOptions::default()).expect("session");
    for stmt in [
        "ALTER SYSTEM SET io_combine_limit = '256kB'",
        "ALTER SYSTEM SET io_workers = 8",
        "ALTER SYSTEM SET extension_control_path = '/opt/ext:$system'",
        "ALTER SYSTEM SET synchronize_seqscans = off",
        "ALTER SYSTEM SET backtrace_functions = 'my_fn,other_fn'",
    ] { s.simple_query(stmt).expect(stmt); }
    s.simple_query("SELECT pg_reload_conf()").expect("reload");
    let io = db.engine().io_settings();
    assert_eq!(io.io_combine_limit_blocks, 32);
    assert_eq!(io.effective_io_combine_limit_blocks(), 16); // clamped by default io_max_combine_limit
    assert_eq!(io.effective_io_combine_limit_bytes(), 16 * 8192);
    assert_eq!(io.io_workers, 8);
    assert_eq!(io.extension_control_path, "/opt/ext:$system");
    assert!(!io.synchronize_seqscans);
    assert_eq!(io.backtrace_functions, "my_fn,other_fn");
    for (k, v) in [("io_combine_limit", "2MB"), ("io_workers", "64"), ("synchronize_seqscans", "maybe")] {
        db.engine().branches().alter_auto_conf(|e| e.push((k.into(), v.into()))).expect("poison");
        assert_eq!(reload_server_settings_atomic(&db).expect_err(k).sqlstate.code(), "22023");
        assert_eq!(db.engine().io_settings(), io);
        db.engine().branches().alter_auto_conf(|e| e.retain(|(ek, ev)| !(ek == k && ev == v))).expect("clean");
    }
    s.simple_query("ALTER SYSTEM RESET ALL").expect("reset all");
    s.simple_query("SELECT pg_reload_conf()").expect("reload reset");
    assert_eq!(db.engine().io_settings(), IoSettings::default());
}

#[test]
fn postmaster_io_and_backend_gucs_apply_only_at_startup() {
    use std::sync::Arc;
    use pgarbor_storage::IoMethod;
    use crate::types::{MemVfs, OpenOptions, SyncMode, Vfs};
    let vfs: Arc<dyn Vfs> = Arc::new(MemVfs::new());
    let opts = OpenOptions {
        vfs: Some(vfs), sync: SyncMode::Off,
        settings: vec![
            ("io_max_combine_limit".into(), "64kB".into()),
            ("io_combine_limit".into(), "256kB".into()),
            ("io_method".into(), "sync".into()),
            ("io_max_concurrency".into(), "128".into()),
            ("ignore_system_indexes".into(), "on".into()),
        ],
        ..OpenOptions::default()
    };
    let db = Database::create("/t/wave92c.pga", opts).expect("create db");
    let io = db.engine().io_settings();
    assert_eq!((io.io_max_combine_limit_blocks, io.io_combine_limit_blocks, io.effective_io_combine_limit_blocks()), (8, 32, 8));
    assert_eq!(io.io_method, IoMethod::Sync);
    assert_eq!(io.io_max_concurrency, 128);
    assert!(io.ignore_system_indexes);
    let mut s = db.session("main", crate::types::SessionOptions::default()).expect("session");
    db.engine().branches().alter_auto_conf(|e| {
        for (k, v) in [("io_max_combine_limit", "512kB"), ("io_combine_limit", "32kB"), ("io_method", "io_uring"), ("io_max_concurrency", "-1"), ("ignore_system_indexes", "off")] {
            e.push((k.into(), v.into()));
        }
    }).expect("seed auto_conf");
    s.simple_query("SELECT pg_reload_conf()").expect("reload");
    let io_after = db.engine().io_settings();
    // CLI -c io_combine_limit=256kB beats auto_conf, still clamped by startup io_max_combine_limit=8.
    assert_eq!((io_after.io_max_combine_limit_blocks, io_after.io_combine_limit_blocks, io_after.effective_io_combine_limit_blocks()), (8, 32, 8));
    assert_eq!((io_after.io_method, io_after.io_max_concurrency, io_after.ignore_system_indexes), (IoMethod::Sync, 128, true));
    let vfs_reopen = db.options().vfs.clone();
    drop(s);
    db.close().expect("close");
    drop(db);
    let db2 = Database::open("/t/wave92c.pga", OpenOptions { vfs: vfs_reopen, sync: SyncMode::Off, ..OpenOptions::default() }).expect("reopen");
    let io2 = db2.engine().io_settings();
    assert_eq!((io2.io_max_combine_limit_blocks, io2.io_combine_limit_blocks, io2.effective_io_combine_limit_blocks()), (64, 4, 4));
    assert_eq!((io2.io_method, io2.io_max_concurrency, io2.ignore_system_indexes), (IoMethod::IoUring, -1, false));
}
