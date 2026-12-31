use super::*;
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Condvar, Mutex};

use crate::reclaim::StandbyReclaimer;
use crate::{
    parse_guc_duration_ms, parse_primary_conninfo_addr, StandbyStatus,
    DEFAULT_WAL_RETRIEVE_RETRY_INTERVAL_MS,
};

#[test]
fn parse_guc_duration_ms_handles_units_zero_and_fallback() {
    let fallback = Duration::from_secs(7);
    assert_eq!(parse_guc_duration_ms("0", fallback), Duration::ZERO);
    assert_eq!(parse_guc_duration_ms("250", fallback), Duration::from_millis(250));
    assert_eq!(parse_guc_duration_ms("250ms", fallback), Duration::from_millis(250));
    assert_eq!(parse_guc_duration_ms("5s", fallback), Duration::from_secs(5));
    assert_eq!(parse_guc_duration_ms("2min", fallback), Duration::from_secs(120));
    assert_eq!(parse_guc_duration_ms("1h", fallback), Duration::from_secs(3_600));
    assert_eq!(parse_guc_duration_ms("1d", fallback), Duration::from_secs(86_400));
    assert_eq!(parse_guc_duration_ms("", fallback), fallback);
    assert_eq!(parse_guc_duration_ms("invalid", fallback), fallback);
    assert_eq!(parse_guc_duration_ms("99999999999999999d", fallback), fallback);
}

#[test]
fn standby_config_with_database_gucs_parses_timeout_and_status_interval() {
    let db = Database::create(
        "memory.pga",
        OpenOptions {
            settings: vec![
                ("wal_receiver_timeout".into(), "4500ms".into()),
                ("wal_receiver_status_interval".into(), "3".into()),
            ],
            ..OpenOptions::in_memory()
        },
    )
    .expect("db");
    let cfg = StandbyConfig::new("pgarbor-repl://127.0.0.1:1", "standby.pga").with_database_gucs(&db);
    assert_eq!(cfg.wal_receiver_timeout, Duration::from_millis(4_500));
    assert_eq!(cfg.wal_receiver_status_interval, Duration::from_secs(3));

    let db_ms = Database::create(
        "memory.pga",
        OpenOptions {
            settings: vec![
                ("wal_receiver_timeout".into(), "0".into()),
                ("wal_receiver_status_interval".into(), "150ms".into()),
            ],
            ..OpenOptions::in_memory()
        },
    )
    .expect("db_ms");
    let cfg_ms =
        StandbyConfig::new("pgarbor-repl://127.0.0.1:1", "standby.pga").with_database_gucs(&db_ms);
    assert_eq!(cfg_ms.wal_receiver_timeout, Duration::ZERO);
    assert_eq!(cfg_ms.wal_receiver_status_interval, Duration::from_millis(150));
}

#[test]
fn follower_poll_timeout_respects_zero_and_caps() {
    let mut cfg = StandbyConfig::new("pgarbor-repl://127.0.0.1:1", "standby.pga");
    cfg.wal_receiver_timeout = Duration::ZERO;
    cfg.wal_receiver_status_interval = Duration::ZERO;
    assert_eq!(follower_poll_timeout(&cfg), FOLLOWER_POLL_MAX);

    cfg.wal_receiver_status_interval = Duration::from_millis(60);
    assert_eq!(follower_poll_timeout(&cfg), Duration::from_millis(60));

    cfg.wal_receiver_timeout = Duration::from_millis(25);
    assert_eq!(follower_poll_timeout(&cfg), Duration::from_millis(25));
}

#[test]
fn follower_emits_periodic_status_ack_and_times_out() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let standby_id = [0x42u8; 16];

    let primary = std::thread::spawn(move || {
        let (mut sock, _) = listener.accept().expect("accept");
        sock.set_read_timeout(Some(Duration::from_secs(2))).expect("timeout");
        let mut magic = [0u8; 8];
        sock.read_exact(&mut magic).expect("magic");
        assert_eq!(magic, REPL_MAGIC);
        sock.write_all(&REPL_MAGIC).expect("reply magic");
        sock.flush().expect("flush magic");
        let _hello = recv_repl_frame(&mut sock).expect("hello");
        send_repl_frame(
            &mut sock,
            &ReplFrame::Welcome(WelcomeMsg {
                protocol_version: REPL_PROTOCOL_VERSION,
                page_size: 8192,
                db_uuid: [1u8; 16],
                writer_id: [2u8; 16],
                writer_epoch: 3,
                page_generation: 0,
                commit_seq: 0,
                page_count: 0,
                mode: MODE_FULL,
                writer_history: Vec::new(),
            }),
        )
        .expect("send welcome");
        sock.flush().expect("flush welcome");
        let ack = match recv_repl_frame(&mut sock).expect("status ack") {
            Some(ReplFrame::Ack(ack)) => ack,
            other => panic!("expected periodic Ack frame, got {other:?}"),
        };
        // Keep socket open silently so the follower hits wal_receiver_timeout instead of EOF.
        std::thread::sleep(Duration::from_millis(450));
        ack
    });

    let data_path = PathBuf::from(format!(
        ".pgarbor-nonexistent-walrcv-test-{}.pga",
        std::process::id()
    ));
    assert!(!data_path.exists());
    let shared = Arc::new(StandbyShared {
        data_path: data_path.clone(),
        status: Mutex::new(StandbyStatus {
            standby_id,
            db_uuid: [0u8; 16],
            writer_id: [0u8; 16],
            writer_epoch: 0,
            page_generation: 0,
            applied_commit_seq: 0,
            applied_page_count: 0,
            history_entries: 0,
            connected: false,
            batches_applied: 0,
        }),
        history: Mutex::new(Vec::new()),
        fatal_error: Mutex::new(None),
        reclaimer: Mutex::new(StandbyReclaimer::new()),
        read_server: Mutex::new(None),
        max_standby_streaming_delay: None,
        stop: AtomicBool::new(false),
        ready_cv: Condvar::new(),
        ready: Mutex::new(false),
    });
    let mut cfg = StandbyConfig::new(format!("pgarbor-repl://{addr}"), data_path);
    cfg.wal_receiver_status_interval = Duration::from_millis(50);
    cfg.wal_receiver_timeout = Duration::from_millis(220);

    let err = run_follower_session(&shared, &cfg, &addr.to_string(), standby_id)
        .expect_err("expected wal_receiver_timeout");
    assert!(
        err.message.contains("terminating walreceiver due to timeout"),
        "unexpected error message: {}",
        err.message
    );
    let ack = primary.join().expect("join primary");
    assert_eq!(ack.standby_id, standby_id);
    assert_eq!(ack.writer_epoch, 3);
}

#[test]
fn parse_primary_conninfo_addr_supports_libpq_and_urls() {
    assert_eq!(parse_primary_conninfo_addr(""), None);
    assert_eq!(parse_primary_conninfo_addr("   "), None);
    assert_eq!(parse_primary_conninfo_addr("host=127.0.0.1"), Some("127.0.0.1:5432".into()));
    assert_eq!(
        parse_primary_conninfo_addr("host='127.0.0.1' port=5439 user='a\\'b'"),
        Some("127.0.0.1:5439".into())
    );
    assert_eq!(parse_primary_conninfo_addr("host=::1 port=5433"), Some("[::1]:5433".into()));
    assert_eq!(
        parse_primary_conninfo_addr("host=bad\\"),
        None
    );
    assert_eq!(parse_primary_conninfo_addr("host='unterminated"), None);
    assert_eq!(parse_primary_conninfo_addr("port=5432"), None);
    assert_eq!(parse_primary_conninfo_addr("host=127.0.0.1 port=0"), None);
    assert_eq!(
        parse_primary_conninfo_addr("postgres://u:p@127.0.0.1:5440/postgres"),
        Some("127.0.0.1:5440".into())
    );
    assert_eq!(
        parse_primary_conninfo_addr("pgarbor://127.0.0.1:5441"),
        Some("127.0.0.1:5441".into())
    );
}

#[test]
fn standby_config_from_and_apply_guc_lookup() {
    let cfg = StandbyConfig::from_guc_lookup("s.pga", |k| match k {
        "recovery_min_apply_delay" => Some("150ms".into()),
        "max_standby_streaming_delay" => Some("-1".into()),
        "primary_conninfo" => Some("host=127.0.0.1 port=5455".into()),
        "primary_slot_name" => Some("slot_a".into()),
        _ => None,
    });
    assert_eq!(
        cfg.wal_retrieve_retry_interval,
        Duration::from_millis(DEFAULT_WAL_RETRIEVE_RETRY_INTERVAL_MS)
    );
    assert_eq!(cfg.recovery_min_apply_delay, Duration::from_millis(150));
    assert_eq!(cfg.max_standby_streaming_delay, None);
    assert_eq!(cfg.primary_url, "127.0.0.1:5455");
    assert_eq!(cfg.primary_slot_name, "slot_a");

    let mut existing = StandbyConfig::new("pgarbor-repl://10.0.0.1:5439", "s.pga");
    existing.apply_guc_lookup(|k| match k {
        "wal_retrieve_retry_interval" => Some("75ms".into()),
        "max_standby_streaming_delay" => Some("12s".into()),
        "primary_conninfo" => Some("host=127.0.0.1 port=5455".into()),
        _ => None,
    });
    assert_eq!(existing.wal_retrieve_retry_interval, Duration::from_millis(75));
    assert_eq!(existing.max_standby_streaming_delay, Some(Duration::from_secs(12)));
    assert_eq!(existing.primary_url, "pgarbor-repl://10.0.0.1:5439");
}

#[test]
fn sleep_interruptible_waits_and_stops_early() {
    let stop = AtomicBool::new(false);
    assert!(sleep_interruptible(&stop, Duration::ZERO));
    let start = Instant::now();
    assert!(sleep_interruptible(&stop, Duration::from_millis(70)));
    assert!(start.elapsed() >= Duration::from_millis(55));

    let stop_flag = Arc::new(AtomicBool::new(false));
    let trigger = Arc::clone(&stop_flag);
    let handle = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(40));
        trigger.store(true, Ordering::Release);
    });
    let start = Instant::now();
    assert!(!sleep_interruptible(&stop_flag, Duration::from_secs(5)));
    assert!(start.elapsed() < Duration::from_millis(500));
    handle.join().expect("trigger");
}

#[test]
fn standby_stops_promptly_during_wal_retrieve_retry_interval() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    drop(listener);
    let data_path = PathBuf::from(format!(
        ".pgarbor-nonexistent-retry-test-{}.pga",
        std::process::id()
    ));
    let mut cfg = StandbyConfig::new("", &data_path);
    cfg.primary_conninfo = format!("host={} port={}", addr.ip(), addr.port());
    cfg.wal_retrieve_retry_interval = Duration::from_secs(10);
    cfg.max_standby_streaming_delay = Some(Duration::from_secs(5));
    let node = StandbyNode::start(cfg).expect("start standby");
    assert_eq!(node.max_standby_streaming_delay(), Some(Duration::from_secs(5)));
    std::thread::sleep(Duration::from_millis(60));
    let start = Instant::now();
    node.shutdown();
    assert!(start.elapsed() < Duration::from_millis(500));
    let _ = std::fs::remove_file(pgarbor_storage::io::sibling_path(&data_path, ".standby.lock"));
}

#[test]
fn parse_primary_conninfo_addr_url_default_port_and_quoted_scheme() {
    assert_eq!(parse_primary_conninfo_addr("postgres://u:p@127.0.0.1/postgres"), Some("127.0.0.1:5432".into()));
    assert_eq!(parse_primary_conninfo_addr("postgresql://127.0.0.1"), Some("127.0.0.1:5432".into()));
    assert_eq!(parse_primary_conninfo_addr("pgarbor://127.0.0.1/db"), Some("127.0.0.1:5432".into()));
    assert_eq!(parse_primary_conninfo_addr("pgarbor-repl://[::1]/db"), Some("[::1]:5432".into()));
    assert_eq!(parse_primary_conninfo_addr("pgarbor-repl://[::1]:5444/db"), Some("[::1]:5444".into()));
    assert_eq!(
        parse_primary_conninfo_addr("host=127.0.0.1 port=5439 options='-c app.url=http://example.com'"),
        Some("127.0.0.1:5439".into())
    );
    assert_eq!(parse_primary_conninfo_addr("http://127.0.0.1:5432"), None);
}

#[test]
fn standby_config_parses_wave90_gucs_and_minus_one_ms() {
    let defaults = StandbyConfig::new("pgarbor-repl://127.0.0.1:1", "s.pga");
    assert_eq!(defaults.max_standby_archive_delay, Some(Duration::from_secs(30)));
    assert!(!defaults.wal_receiver_create_temp_slot);
    assert!(defaults.hot_standby);
    assert!(!defaults.hot_standby_feedback);

    let cfg = StandbyConfig::from_guc_lookup("s.pga", |k| match k {
        "max_standby_archive_delay" => Some("-1ms".into()),
        "max_standby_streaming_delay" => Some("-1 ms".into()),
        "wal_receiver_create_temp_slot" => Some("on".into()),
        "hot_standby" => Some("off".into()),
        "hot_standby_feedback" => Some("true".into()),
        _ => None,
    });
    assert_eq!(cfg.max_standby_archive_delay, None);
    assert_eq!(cfg.max_standby_streaming_delay, None);
    assert!(cfg.wal_receiver_create_temp_slot);
    assert!(!cfg.hot_standby);
    assert!(cfg.hot_standby_feedback);

    let cfg2 = StandbyConfig::from_guc_lookup("s.pga", |k| match k {
        "max_standby_archive_delay" => Some("15s".into()),
        "max_standby_streaming_delay" => Some("-1s".into()),
        "wal_receiver_create_temp_slot" => Some("0".into()),
        "hot_standby" => Some("yes".into()),
        "hot_standby_feedback" => Some("bogus".into()),
        _ => None,
    });
    assert_eq!(cfg2.max_standby_archive_delay, Some(Duration::from_secs(15)));
    assert_eq!(cfg2.max_standby_streaming_delay, Some(Duration::from_secs(30)));
    assert!(!cfg2.wal_receiver_create_temp_slot);
    assert!(cfg2.hot_standby);
    assert!(!cfg2.hot_standby_feedback);
}

#[test]
fn hot_standby_off_skips_opening_read_server_even_when_file_exists() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    drop(listener);
    let data_path = std::env::temp_dir().join(format!("pgarbor-hot-standby-off-{}.pga", std::process::id()));
    let _ = std::fs::remove_file(&data_path);
    let db = Database::create(&data_path, OpenOptions::default()).expect("create db");
    db.close().expect("close db");

    let mut cfg = StandbyConfig::new(format!("pgarbor-repl://{addr}"), &data_path);
    cfg.hot_standby = false;
    cfg.hot_standby_feedback = true;
    cfg.wal_receiver_create_temp_slot = true;
    cfg.max_standby_archive_delay = None;
    let node = StandbyNode::start(cfg).expect("start standby");
    assert!(!node.hot_standby());
    assert!(node.hot_standby_feedback());
    assert!(node.wal_receiver_create_temp_slot());
    assert_eq!(node.max_standby_archive_delay(), None);
    node.wait_ready(Duration::from_secs(2)).expect("ready");
    assert!(node.read_addr().is_none(), "hot_standby = off must skip opening read server");
    assert!(node.latest_db().is_none());
    node.shutdown();

    let _ = std::fs::remove_file(&data_path);
    let _ = std::fs::remove_file(pgarbor_storage::io::sibling_path(&data_path, ".standby.lock"));
}
