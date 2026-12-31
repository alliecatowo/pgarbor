use super::*;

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
