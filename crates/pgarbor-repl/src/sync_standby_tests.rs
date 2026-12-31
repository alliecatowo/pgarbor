use super::*;
use std::sync::Arc;

use crate::primary::SyncAckHub;
use crate::{ReplicationServer, ReplicationServerConfig, StandbyNode};

#[test]
fn parse_sync_standby_names_valid_grammar() {
    assert_eq!(SyncStandbyNames::parse("").expect("empty"), SyncStandbyNames::Disabled);
    assert_eq!(SyncStandbyNames::parse("  \t\n ").expect("ws"), SyncStandbyNames::Disabled);

    let star = SyncStandbyNames::parse("*").expect("star");
    assert_eq!(
        star,
        SyncStandbyNames::Configured {
            method: SyncStandbyMethod::First,
            num_sync: 1,
            members: vec![SyncStandbyMember::Any],
        }
    );
    assert!(star.matches(""));
    assert!(star.matches("replica_1"));
    assert_eq!(star.priority_of("anything"), 1);

    let list = SyncStandbyNames::parse("node_a, \"node-b\", \"a\"\"b\", \"*\", \"FIRST\", \"ANY\"")
        .expect("list");
    assert_eq!(list.method(), Some(SyncStandbyMethod::First));
    assert_eq!(list.required_standbys(), 1);
    assert_eq!(list.priority_of("node_a"), 1);
    assert_eq!(list.priority_of("node-b"), 2);
    assert_eq!(list.priority_of("a\"b"), 3);
    assert_eq!(list.priority_of("*"), 4);
    assert_eq!(list.priority_of("FIRST"), 5);
    assert_eq!(list.priority_of("ANY"), 6);
    assert_eq!(list.priority_of("other"), 0);
    // Case-insensitive matching per PostgreSQL 18.7 `pg_strcasecmp`.
    assert_eq!(list.priority_of("NODE_A"), 1);

    let legacy = SyncStandbyNames::parse("2 (s1, s2, s3)").expect("legacy NUM (list)");
    assert_eq!(legacy.method(), Some(SyncStandbyMethod::First));
    assert_eq!(legacy.required_standbys(), 2);
    assert_eq!(legacy.members().len(), 3);

    let first = SyncStandbyNames::parse("first 2 (s1, s2, s3)").expect("first");
    assert_eq!(first.method(), Some(SyncStandbyMethod::First));
    assert_eq!(first.required_standbys(), 2);
    assert_eq!(first.members().len(), 3);

    let any = SyncStandbyNames::parse("AnY 2 (s1, \"s 2\", *)").expect("any");
    assert_eq!(any.method(), Some(SyncStandbyMethod::Any));
    assert_eq!(any.required_standbys(), 2);
    assert_eq!(any.priority_of("s1"), 1);
    assert_eq!(any.priority_of("s 2"), 1);
    assert_eq!(any.priority_of("whatever"), 1);

    let unicode = SyncStandbyNames::parse("café, node$1").expect("unicode and dollar");
    assert_eq!(unicode.priority_of("café"), 1);
    assert_eq!(unicode.priority_of("node$1"), 2);
}

#[test]
fn parse_sync_standby_names_rejects_invalid_syntax() {
    let cases = [
        "FIRST 0 (a)",
        "ANY 0 (a)",
        "FIRST -1 (a)",
        "ANY 999999999999999999 (a)",
        "FIRST 1 ()",
        "FIRST 1 a",
        "FIRST (a)",
        "ANY 1 (a) extra",
        "ANY 1 (a",
        "a, , b",
        "a,",
        ",a",
        "\"unterminated",
        "\"\"",
        "node-1",
        "first, second",
        "FIRST 1 (FIRST)",
        "ANY 1 (ANY)",
        "123abc",
    ];
    for raw in cases {
        let err = SyncStandbyNames::parse(raw).expect_err(&format!("must reject: {raw:?}"));
        assert_eq!(err.sqlstate, SqlState::INVALID_PARAMETER_VALUE, "bad sqlstate for {raw:?}");
    }
}

#[test]
fn sync_standby_matching_first_and_any_semantics() {
    let disabled = SyncStandbyNames::Disabled;
    assert!(disabled.is_commit_satisfied(99, &[]));
    assert_eq!(disabled.satisfied_commit_seq(&[("a", 10)]), None);
    assert_eq!(disabled.sync_states(&[("a", 10)]), vec![SyncStandbyState::Async]);

    let first2 = SyncStandbyNames::parse("FIRST 2 (a, b, c)").expect("first2");
    let standbys = [("other", 100), ("c", 50), ("b", 20), ("a", 10)];
    assert_eq!(first2.sync_states(&standbys), vec![
        SyncStandbyState::Async,
        SyncStandbyState::Potential,
        SyncStandbyState::Sync,
        SyncStandbyState::Sync,
    ]);
    // Top 2 priority standbys are a (10) and b (20), so guaranteed durable seq is 10.
    assert_eq!(first2.satisfied_commit_seq(&standbys), Some(10));
    assert!(first2.is_commit_satisfied(10, &standbys));
    assert!(!first2.is_commit_satisfied(11, &standbys));
    assert_eq!(first2.satisfied_commit_seq(&[("a", 10)]), None);

    let any2 = SyncStandbyNames::parse("ANY 2 (a, b, c)").expect("any2");
    assert_eq!(any2.sync_states(&standbys), vec![
        SyncStandbyState::Async,
        SyncStandbyState::Quorum,
        SyncStandbyState::Quorum,
        SyncStandbyState::Quorum,
    ]);
    // Two highest matching seqs are c (50) and b (20) => 20.
    assert_eq!(any2.satisfied_commit_seq(&standbys), Some(20));
    assert!(any2.is_commit_satisfied(20, &standbys));
    assert!(!any2.is_commit_satisfied(21, &standbys));
    assert_eq!(any2.satisfied_commit_seq(&[("a", 10), ("other", 99)]), None);
}

#[test]
fn sync_ack_hub_wait_for_sync_standby_names() {
    let hub = SyncAckHub::new();
    let id_a = [1u8; 16];
    let id_b = [2u8; 16];
    let id_c = [3u8; 16];
    hub.register_standby_name(id_a, "alpha");
    hub.register_standby_name(id_b, "beta");
    hub.register_standby_name(id_c, "gamma");

    let names = SyncStandbyNames::parse("ANY 2 (alpha, beta, gamma)").expect("names");
    let h = Arc::clone(&hub);
    let waiter = std::thread::spawn(move || {
        h.wait_for_sync_standby_ack(42, &names, Duration::from_secs(2))
    });
    hub.record_ack(id_a, 1, 1, 42);
    std::thread::sleep(Duration::from_millis(25));
    hub.record_ack(id_c, 1, 1, 45);
    let res = waiter.join().expect("join").expect("quorum satisfied");
    assert_eq!(res.commit_seq, 42);
    assert_eq!(res.acked_standbys, 2);

    // Timeout when required named standby has not acked.
    let first1 = SyncStandbyNames::parse("FIRST 1 (beta)").expect("beta");
    let err = hub
        .wait_for_sync_standby_ack(42, &first1, Duration::from_millis(40))
        .expect_err("beta has not acked");
    assert_eq!(err.sqlstate, SqlState::QUERY_CANCELED);
}

#[test]
fn parse_synchronized_standby_slots_and_archive_timeout() {
    assert_eq!(parse_synchronized_standby_slots("").expect("empty"), Vec::<String>::new());
    assert_eq!(parse_synchronized_standby_slots("   ").expect("ws"), Vec::<String>::new());
    assert_eq!(
        parse_synchronized_standby_slots("slot_1, \"slot_2\", standby_a").expect("list"),
        vec!["slot_1", "slot_2", "standby_a"]
    );
    let long_slot = "a".repeat(64);
    for bad in ["slot1,,slot2", "slot1,", ",slot1", "BadCase", "bad-name", "\"unterminated", &long_slot] {
        assert!(
            parse_synchronized_standby_slots(bad).is_err(),
            "expected error for synchronized_standby_slots={bad:?}"
        );
    }

    assert_eq!(parse_archive_timeout("0").expect("0"), Duration::ZERO);
    assert_eq!(parse_archive_timeout("60").expect("60"), Duration::from_secs(60));
    assert_eq!(parse_archive_timeout("2min").expect("2min"), Duration::from_secs(120));
    assert_eq!(parse_archive_timeout("1h").expect("1h"), Duration::from_secs(3_600));
    assert_eq!(parse_archive_timeout("2000ms").expect("2000ms"), Duration::from_secs(2));
    assert_eq!(
        parse_archive_timeout("1073741823").expect("max"),
        Duration::from_secs(MAX_ARCHIVE_TIMEOUT_SECS)
    );
    for bad in ["-1", "1073741824", "abc", "10foo", ""] {
        assert!(parse_archive_timeout(bad).is_err(), "expected error for archive_timeout={bad:?}");
    }
}

#[test]
fn replication_server_config_wires_and_validates_gucs() {
    let cfg = ReplicationServerConfig::from_guc_lookup(|k| match k {
        "synchronous_standby_names" => Some("FIRST 1 (stby_a, stby_b)".into()),
        "synchronized_standby_slots" => Some("phys_1, phys_2".into()),
        "archive_timeout" => Some("5min".into()),
        _ => None,
    })
    .expect("valid cfg");
    assert_eq!(cfg.synchronous_standby_names.priority_of("stby_b"), 2);
    assert_eq!(cfg.synchronized_standby_slots, vec!["phys_1", "phys_2"]);
    assert_eq!(cfg.archive_timeout, Duration::from_secs(300));

    let db = pgarbor::Database::create(
        "memory.pga",
        pgarbor::OpenOptions {
            settings: vec![
                ("synchronous_standby_names".into(), "ANY 1 (r1, r2)".into()),
                ("synchronized_standby_slots".into(), "s_main".into()),
                ("archive_timeout".into(), "45".into()),
            ],
            ..pgarbor::OpenOptions::in_memory()
        },
    )
    .expect("db");
    let srv_cfg = ReplicationServerConfig::default().with_database_gucs(&db).expect("db gucs");
    let srv = ReplicationServer::start(db, srv_cfg).expect("start repl server");
    assert_eq!(srv.synchronous_standby_names().method(), Some(SyncStandbyMethod::Any));
    assert_eq!(srv.synchronized_standby_slots(), &["s_main".to_string()]);
    assert_eq!(srv.archive_timeout(), Duration::from_secs(45));
    srv.shutdown().expect("shutdown");

    let mut invalid_cfg = ReplicationServerConfig::default();
    invalid_cfg.archive_timeout = Duration::from_secs(MAX_ARCHIVE_TIMEOUT_SECS + 1);
    assert_eq!(invalid_cfg.validate().unwrap_err().sqlstate, SqlState::INVALID_PARAMETER_VALUE);
}

#[test]
fn standby_sync_replication_slots_and_audit_tightenings() {
    let mut cfg = StandbyConfig::from_guc_lookup("s.pga", |k| match k {
        "sync_replication_slots" => Some("on".into()),
        "hot_standby_feedback" => Some("off".into()),
        "primary_slot_name" => Some("phys_slot".into()),
        "wal_receiver_create_temp_slot" => Some("on".into()),
        "max_standby_archive_delay" => Some("2147483648ms".into()),
        _ => None,
    });
    assert!(cfg.sync_replication_slots);
    assert!(!cfg.hot_standby_feedback);
    assert!(!cfg.uses_temp_slot(), "permanent primary_slot_name disables temp slot");
    // Out-of-range max_standby_archive_delay (> i32::MAX ms) falls back to default 30s.
    assert_eq!(cfg.max_standby_archive_delay, Some(Duration::from_secs(30)));

    let err = cfg.validate().expect_err("requires hot_standby_feedback");
    assert!(err.detail.as_deref().is_some_and(|d| d.contains("hot_standby_feedback")));

    cfg.hot_standby_feedback = true;
    cfg.primary_slot_name.clear();
    assert!(cfg.uses_temp_slot());
    let err2 = cfg.validate().expect_err("requires primary_slot_name");
    assert!(err2.detail.as_deref().is_some_and(|d| d.contains("primary_slot_name")));

    cfg.primary_slot_name = "phys_slot".into();
    cfg.validate().expect("valid slot sync config");

    // StandbyNode::start enforces validation before opening locks or sockets.
    let mut bad = StandbyConfig::new("pgarbor-repl://127.0.0.1:1", "s.pga");
    bad.sync_replication_slots = true;
    assert!(StandbyNode::start(bad).is_err());
}

#[test]
fn sync_ack_hub_unregister_and_first_timeout_count() {
    let hub = SyncAckHub::new();
    let id_a = [10u8; 16];
    let id_b = [11u8; 16];
    hub.register_standby_name(id_a, "a");
    hub.register_standby_name(id_b, "b");
    hub.record_ack(id_a, 1, 1, 10);
    hub.record_ack(id_b, 1, 1, 42);

    // FIRST 1 (a, b): `a` is top priority and still at 10 < 42, so timeout reports 0/1 (not 1/1).
    let first1 = SyncStandbyNames::parse("FIRST 1 (a, b)").expect("first1");
    let err = hub
        .wait_for_sync_standby_ack(42, &first1, Duration::from_millis(40))
        .expect_err("a has not acked 42");
    assert_eq!(err.sqlstate, SqlState::QUERY_CANCELED);
    assert!(err.message.contains("(acked 0/1)"), "expected acked 0/1, got: {}", err.message);

    // Disconnecting `a` unregisters it from both maps and wakes the waiter so `b` promotes to sync.
    let h = Arc::clone(&hub);
    let first1_bg = first1.clone();
    let waiter = std::thread::spawn(move || {
        h.wait_for_sync_standby_ack(42, &first1_bg, Duration::from_secs(2))
    });
    std::thread::sleep(Duration::from_millis(20));
    hub.unregister_standby(id_a);
    let res = waiter.join().expect("join").expect("b satisfies FIRST 1 after a disconnects");
    assert_eq!(res.commit_seq, 42);
    assert_eq!(res.acked_standbys, 1);
    assert_eq!(hub.standby_positions(), vec![(id_b, 42)]);

    // Stale disconnect generation must not wipe a reconnected standby with the same id.
    let g1 = hub.register_standby_conn(id_a);
    let g2 = hub.register_standby_conn(id_a);
    hub.register_standby_name(id_a, "a");
    hub.record_ack(id_a, 1, 1, 99);
    hub.unregister_standby_conn(id_a, g1);
    assert_eq!(hub.standby_positions(), vec![(id_a, 99), (id_b, 42)]);
    hub.unregister_standby_conn(id_a, g2);
    assert_eq!(hub.standby_positions(), vec![(id_b, 42)]);

    // Named standby without any Ack yet still holds priority under FIRST 1 (a, b).
    hub.register_standby_name(id_a, "a");
    let err2 = hub
        .wait_for_sync_standby_ack(42, &first1, Duration::from_millis(40))
        .expect_err("named standby a with no ack yet must block b");
    assert_eq!(err2.sqlstate, SqlState::QUERY_CANCELED);
    assert!(err2.message.contains("(acked 0/1)"), "got: {}", err2.message);
}

#[test]
fn debug_logical_replication_streaming_parse_and_config_wiring() {
    assert_eq!(DebugLogicalReplStreaming::default(), DebugLogicalReplStreaming::Buffered);
    assert_eq!(DebugLogicalReplStreaming::parse("buffered").expect("buffered"), DebugLogicalReplStreaming::Buffered);
    assert_eq!(DebugLogicalReplStreaming::parse(" IMMEDIATE ").expect("immediate"), DebugLogicalReplStreaming::Immediate);
    assert!(DebugLogicalReplStreaming::Immediate.is_immediate());
    assert!(!DebugLogicalReplStreaming::Buffered.is_immediate());
    assert_eq!(
        DebugLogicalReplStreaming::parse("bogus").unwrap_err().sqlstate,
        SqlState::INVALID_PARAMETER_VALUE
    );

    let cfg = ReplicationServerConfig::from_guc_lookup(|k| match k {
        "debug_logical_replication_streaming" => Some("immediate".into()),
        _ => None,
    })
    .expect("valid cfg");
    assert_eq!(cfg.debug_logical_replication_streaming, DebugLogicalReplStreaming::Immediate);
    assert!(ReplicationServerConfig::from_guc_lookup(|k| match k {
        "debug_logical_replication_streaming" => Some("invalid".into()),
        _ => None,
    })
    .is_err());
}
