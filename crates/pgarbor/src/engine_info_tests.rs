use super::*;
use crate::types::SessionOptions;
use pgarbor_common::SqlState;

#[test]
fn unix_ms_maps_to_pg_epoch() {
    assert_eq!(unix_ms_to_timestamptz(946_684_800_000), 0);
    assert_eq!(unix_ms_to_timestamptz(946_684_800_001), 1_000);
    assert_eq!(unix_ms_to_timestamptz(0), -PG_EPOCH_UNIX_US);
}

#[test]
fn unix_ms_conversion_does_not_overflow() {
    // Huge inputs saturate instead of wrapping.
    let v = unix_ms_to_timestamptz(u64::MAX);
    assert!(v > 0);
}

#[test]
fn target_superuser_can_administer_branch_without_matching_database() {
    let db = Database::in_memory().expect("in-memory database");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query("CREATE ROLE plain").expect("create role");
    db.create_branch("dev", "main").expect("create branch");
    let shared = s.handle.shared().clone();
    let svc = SessionServices {
        db: &db,
        shared: &shared,
        prepared: &s.prepared,
        listen: &s.listen,
        database_name: "missing".to_string(),
        in_block: false,
        read_only: false,
        signatures: &s.signatures,
    };
    svc.require_branch_admin("dev", "postgres").expect("target superuser");
    assert_eq!(svc.require_branch_admin("dev", "plain").unwrap_err().sqlstate, SqlState::INSUFFICIENT_PRIVILEGE);
    assert_eq!(svc.require_branch_admin("dev", "absent").unwrap_err().sqlstate, SqlState::INSUFFICIENT_PRIVILEGE);
}

#[test]
fn activity_and_notify_over_session() {
    let db = Database::in_memory().expect("in-memory database");
    let s = db.session("main", SessionOptions::default()).expect("session");
    let shared = s.handle.shared().clone();
    let svc = SessionServices {
        db: &db,
        shared: &shared,
        prepared: &s.prepared,
        listen: &s.listen,
        signatures: &s.signatures,
        database_name: "postgres".to_string(),
        in_block: false,
        read_only: false,
    };
    let rows = svc.activity().expect("activity");
    assert_eq!(rows.iter().filter(|r| r.pid == svc.backend_pid()).count(), 1);
    svc.notify("ch", "hi").expect("notify");
    assert_eq!(s.listen.borrow().notifies, vec![("ch".to_string(), "hi".to_string())]);
}

#[test]
fn replication_origin_session_setup_enforces_max_active_replication_origins() {
    let db_zero = Database::create(
        "memory.pga",
        crate::OpenOptions {
            settings: vec![("max_active_replication_origins".into(), "0".into())],
            ..crate::OpenOptions::in_memory()
        },
    )
    .expect("db zero");
    let mut s = db_zero.session("main", SessionOptions::default()).expect("session");
    s.simple_query("SELECT pg_replication_origin_create('o1')").expect("create");
    let err = s
        .simple_query("SELECT pg_replication_origin_session_setup('o1')")
        .expect_err("max_active=0 must reject setup");
    assert_eq!(err.sqlstate.code(), "55000");
    assert_eq!(
        err.message,
        "cannot query or manipulate replication origin when max_active_replication_origins is 0"
    );

    let db_one = Database::create(
        "memory.pga",
        crate::OpenOptions {
            settings: vec![("max_active_replication_origins".into(), "1".into())],
            ..crate::OpenOptions::in_memory()
        },
    )
    .expect("db one");
    let mut s1 = db_one.session("main", SessionOptions::default()).expect("s1");
    let mut s2 = db_one.session("main", SessionOptions::default()).expect("s2");
    s1.simple_query("SELECT pg_replication_origin_create('a')").expect("create a");
    s1.simple_query("SELECT pg_replication_origin_create('b')").expect("create b");
    s1.simple_query("SELECT pg_replication_origin_session_setup('a')").expect("setup a");
    let err = s2
        .simple_query("SELECT pg_replication_origin_session_setup('b')")
        .expect_err("limit exceeded must reject setup");
    assert_eq!(err.sqlstate.code(), "53400");
    assert_eq!(
        err.message,
        "could not find free replication state slot for replication origin with ID 2"
    );
    assert_eq!(
        err.hint.as_deref(),
        Some("Increase \"max_active_replication_origins\" and try again.")
    );
}

#[test]
fn replication_origin_try_setup_session_is_atomic_under_race() {
    use pgarbor_exec::replication_origin::ReplicationOrigins;
    let db = Database::create(
        "memory.pga",
        crate::OpenOptions {
            settings: vec![("max_active_replication_origins".into(), "1".into())],
            ..crate::OpenOptions::in_memory()
        },
    )
    .expect("db");
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
    let run = |origin_oid: Oid| {
        let db = db.clone();
        let barrier = std::sync::Arc::clone(&barrier);
        std::thread::spawn(move || {
            let s = db.session("main", SessionOptions::default()).expect("session");
            let shared = s.handle.shared().clone();
            let svc = SessionServices {
                db: &db,
                shared: &shared,
                prepared: &s.prepared,
                listen: &s.listen,
                signatures: &s.signatures,
                database_name: "postgres".to_string(),
                in_block: false,
                read_only: false,
            };
            barrier.wait();
            let res = svc.try_setup_session(origin_oid);
            // Hold session alive until both threads have completed setup attempt.
            barrier.wait();
            res
        })
    };
    let t1 = run(1);
    let t2 = run(2);
    let r1 = t1.join().expect("t1");
    let r2 = t2.join().expect("t2");
    let ok_count = usize::from(r1.is_ok()) + usize::from(r2.is_ok());
    assert_eq!(ok_count, 1, "exactly one racer must win: r1={r1:?}, r2={r2:?}");
    let err = r1.err().or_else(|| r2.err()).expect("one error");
    assert_eq!(err.sqlstate.code(), "53400");
}

#[test]
fn reload_config_warns_on_invalid_replication_gucs() {
    let settings = [
        ("sync_replication_slots", "on"),
        ("hot_standby_feedback", "off"),
        ("synchronized_standby_slots", "BadSlot"),
        ("synchronous_standby_names", "FIRST 1 (a"),
        ("debug_logical_replication_streaming", "immediate"),
    ]
    .into_iter()
    .map(|(k, v)| (k.into(), v.into()))
    .collect();
    let db = Database::create("memory.pga", crate::OpenOptions { settings, ..crate::OpenOptions::in_memory() }).expect("db");
    let logs = validate_replication_config_on_reload(&db);
    for pat in [
        "hot_standby_feedback",
        "primary_slot_name",
        "synchronized_standby_slots",
        "synchronous_standby_names",
    ] {
        assert!(logs.iter().any(|l| l.contains(pat)), "missing warning for {pat}: {logs:?}");
    }
    assert!(
        !logs.iter().any(|l| l.contains("debug_logical_replication_streaming")),
        "valid immediate value must not warn: {logs:?}"
    );
    // Single source of truth rejects subtle syntax errors (not just unbalanced quotes/parens).
    let subtle = [("synchronous_standby_names", "FIRST 0 (a)"), ("synchronized_standby_slots", "s1,,s2")]
        .into_iter()
        .map(|(k, v)| (k.into(), v.into()))
        .collect();
    let db2 = Database::create("memory.pga", crate::OpenOptions { settings: subtle, ..crate::OpenOptions::in_memory() }).expect("db2");
    let logs2 = validate_replication_config_on_reload(&db2);
    assert!(logs2.iter().any(|l| l.contains("synchronous_standby_names")), "must reject FIRST 0: {logs2:?}");
    assert!(logs2.iter().any(|l| l.contains("synchronized_standby_slots")), "must reject empty slot: {logs2:?}");

    // Invalid enum value for debug_logical_replication_streaming fails closed with 22023.
    let bad_enum = [("debug_logical_replication_streaming", "bogus")]
        .into_iter()
        .map(|(k, v)| (k.into(), v.into()))
        .collect();
    let err = match Database::create("memory.pga", crate::OpenOptions { settings: bad_enum, ..crate::OpenOptions::in_memory() }) {
        Ok(_) => panic!("must reject bogus enum"),
        Err(e) => e,
    };
    assert_eq!(err.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
}
