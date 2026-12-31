use super::*;
use crate::{EngineOptions, SessionRequest};
use pgarbor_branches::{CreateOptions, CreateSource};
use pgarbor_common::KvWrite;
use pgarbor_storage::{MemVfs, SyncMode};

fn test_engine() -> Arc<Engine> {
    let opts = EngineOptions { vfs: Some(Arc::new(MemVfs::new())), sync: SyncMode::Off, ..Default::default() };
    Engine::create(std::path::Path::new("/test/logical_slots.pga"), &opts).unwrap()
}

fn slot_opts(name: &str, temporary: bool) -> CreateSlotOptions {
    let mut opts = CreateSlotOptions::new(name, "pgoutput");
    opts.temporary = temporary;
    opts.export_snapshot = false;
    opts
}

#[test]
fn create_slot_for_session_rejects_active_write_xid() {
    let e = test_engine();
    let req = SessionRequest::embedded("main");
    let s = e.attach_session(&req).unwrap();
    let mut txn = e.begin(&s, &TxnOptions { kind: TxnKind::Explicit, ..Default::default() }).unwrap();
    txn.begin_statement().unwrap();
    txn.kv("INSERT").put(b"k", b"v").unwrap();
    txn.request_xid();
    assert!(s.shared().backend_xid().is_some());

    let err = e
        .logical_slots()
        .create_slot_for_session(&e, s.shared(), &slot_opts("s_xid", false), e.logical_change_log(), Some(Duration::from_millis(50)))
        .unwrap_err();
    assert_eq!(err.sqlstate.code(), "55000");
    assert!(e.logical_slots().get_slot("s_xid").is_none());
    let _ = txn.rollback();
}

#[test]
fn temp_slot_for_session_disappears_on_drop_and_cross_branch_drop_rejected() {
    let e = test_engine();
    let main_req = SessionRequest::embedded("main");
    let main_s = e.attach_session(&main_req).unwrap();
    let temp_res = e
        .logical_slots()
        .create_slot_for_session(&e, main_s.shared(), &slot_opts("tmp_slot", true), e.logical_change_log(), Some(Duration::from_millis(50)))
        .unwrap();
    assert_eq!(temp_res.slot.owner_session, Some(main_s.id().0));
    assert!(e.logical_slots().get_slot("tmp_slot").is_some());
    drop(main_s);
    assert!(e.logical_slots().get_slot("tmp_slot").is_none(), "temporary slot must drop with owning session");

    let main_s2 = e.attach_session(&main_req).unwrap();
    let main_branch = main_s2.shared().branch;
    e.logical_slots()
        .create_slot_for_session(&e, main_s2.shared(), &slot_opts("perm_main", false), e.logical_change_log(), Some(Duration::from_millis(50)))
        .unwrap();
    let other = e
        .create_branch("other", &CreateSource::branch("main"), &CreateOptions::default())
        .unwrap();
    let err = e.logical_slots().drop_slot_on_branch("perm_main", None, Some(other.id)).unwrap_err();
    assert_eq!(err.sqlstate.code(), "42704");
    assert!(e.logical_slots().get_slot("perm_main").is_some());
    e.logical_slots().drop_slot_on_branch("perm_main", None, Some(main_branch)).unwrap();
    assert!(e.logical_slots().get_slot("perm_main").is_none());
}

#[test]
fn create_slot_for_session_rejects_failover_and_export_snapshot_0a000() {
    let e = test_engine();
    let s = e.attach_session(&SessionRequest::embedded("main")).unwrap();

    let mut failover_opts = slot_opts("s_failover", false);
    failover_opts.failover = true;
    let err = e
        .logical_slots()
        .create_slot_for_session(&e, s.shared(), &failover_opts, e.logical_change_log(), Some(Duration::from_millis(50)))
        .unwrap_err();
    assert_eq!(err.sqlstate.code(), "0A000");
    assert!(e.logical_slots().get_slot("s_failover").is_none());

    let mut export_opts = slot_opts("s_export", false);
    export_opts.export_snapshot = true;
    let err = e
        .logical_slots()
        .create_slot_for_session(&e, s.shared(), &export_opts, e.logical_change_log(), Some(Duration::from_millis(50)))
        .unwrap_err();
    assert_eq!(err.sqlstate.code(), "0A000");
    assert!(e.logical_slots().get_slot("s_export").is_none());
}

#[test]
fn create_slot_for_session_rejects_dropped_temp_session() {
    let e = test_engine();
    let s = e.attach_session(&SessionRequest::embedded("main")).unwrap();
    let shared = Arc::clone(s.shared());
    drop(s);
    let err = e
        .logical_slots()
        .create_slot_for_session(&e, &shared, &slot_opts("orphan_tmp", true), e.logical_change_log(), Some(Duration::from_millis(50)))
        .unwrap_err();
    assert_eq!(err.sqlstate.code(), "55000");
    assert!(e.logical_slots().get_slot("orphan_tmp").is_none());
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn create_slot_for_session_rejects_post_wait_write_xid_and_dup_race() {
    let e = test_engine();
    let req = SessionRequest::embedded("main");

    // Post-wait backend_xid check: caller acquires a write XID while waiting on another writer.
    let writer = e.attach_session(&req).unwrap();
    let mut wtxn = e.begin(&writer, &TxnOptions { kind: TxnKind::Explicit, ..Default::default() }).unwrap();
    wtxn.begin_statement().unwrap();
    wtxn.kv("INSERT").put(b"k1", b"v1").unwrap();
    wtxn.request_xid();

    let caller = e.attach_session(&req).unwrap();
    let caller_shared = Arc::clone(caller.shared());
    let e_bg = Arc::clone(&e);
    let handle = std::thread::spawn(move || {
        e_bg.logical_slots().create_slot_for_session(
            &e_bg,
            &caller_shared,
            &slot_opts("s_post_wait_xid", false),
            e_bg.logical_change_log(),
            Some(Duration::from_secs(2)),
        )
    });
    while e.logical_slots().waiters.load(Ordering::Acquire) == 0 {
        std::thread::yield_now();
    }
    let mut ctxn = e.begin(&caller, &TxnOptions { kind: TxnKind::Explicit, ..Default::default() }).unwrap();
    ctxn.begin_statement().unwrap();
    ctxn.kv("INSERT").put(b"k2", b"v2").unwrap();
    ctxn.request_xid();
    let _ = wtxn.rollback();
    e.logical_slots().notify_writer_finished();

    let err = handle.join().unwrap().unwrap_err();
    assert_eq!(err.sqlstate.code(), "55000");
    assert!(e.logical_slots().get_slot("s_post_wait_xid").is_none());
    let _ = ctxn.rollback();

    // Duplicate-slot race while waiting: another session registers the same slot name before waiter resumes.
    let writer2 = e.attach_session(&req).unwrap();
    let mut wtxn2 = e.begin(&writer2, &TxnOptions { kind: TxnKind::Explicit, ..Default::default() }).unwrap();
    wtxn2.begin_statement().unwrap();
    wtxn2.kv("INSERT").put(b"k3", b"v3").unwrap();
    wtxn2.request_xid();

    let caller2 = e.attach_session(&req).unwrap();
    let caller2_shared = Arc::clone(caller2.shared());
    let e_bg2 = Arc::clone(&e);
    let handle2 = std::thread::spawn(move || {
        e_bg2.logical_slots().create_slot_for_session(
            &e_bg2,
            &caller2_shared,
            &slot_opts("s_race", false),
            e_bg2.logical_change_log(),
            Some(Duration::from_secs(2)),
        )
    });
    while e.logical_slots().waiters.load(Ordering::Acquire) == 0 {
        std::thread::yield_now();
    }
    let racer_slot = build_logical_slot(NewSlotParams {
        opts: &slot_opts("s_race", false),
        branch: caller2.shared().branch,
        branch_generation: 0,
        database: caller2.shared().database_oid,
        owner_session: writer2.id().0,
        consistent_point_lsn: 1,
        catalog_xmin: 1,
        consistent_commit_seq: pgarbor_common::CommitSeq(1),
        exported_snapshot: None,
    });
    e.logical_slots().lock().insert("s_race".to_string(), racer_slot);
    let _ = wtxn2.rollback();
    e.logical_slots().notify_writer_finished();

    let err2 = handle2.join().unwrap().unwrap_err();
    assert_eq!(err2.sqlstate.code(), "42710");
    assert_eq!(e.logical_slots().get_slot("s_race").unwrap().consistent_commit_seq.0, 1);
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn session_drop_unregisters_before_dropping_temp_slots() {
    let e = test_engine();
    let s = e.attach_session(&SessionRequest::embedded("main")).unwrap();
    let id = s.id();
    let shared = Arc::clone(s.shared());

    // Hold the logical slot manager mutex while dropping `s`: `SessionHandle::drop`
    // must unregister `id` strictly before entering `drop_temp_slots_for_session` so
    // a concurrent `create_slot_for_session(..., temporary: true)` can never pass
    // `ensure_temp_session_active` after temporary slot cleanup runs.
    let mut slots_guard = e.logical_slots().lock();
    let drop_thread = std::thread::spawn(move || drop(s));

    let deadline = Instant::now() + Duration::from_secs(2);
    let unregistered_before_slot_lock = loop {
        if e.sessions().get(id).is_none() {
            break true;
        }
        if Instant::now() >= deadline {
            break false;
        }
        std::thread::yield_now();
    };

    // Simulate a temporary slot inserted just before `unregister` ran; it must be
    // reaped once `drop_temp_slots_for_session` acquires the mutex.
    let in_flight = build_logical_slot(NewSlotParams {
        opts: &slot_opts("in_flight_tmp", true),
        branch: shared.branch,
        branch_generation: 0,
        database: shared.database_oid,
        owner_session: id.0,
        consistent_point_lsn: 1,
        catalog_xmin: 1,
        consistent_commit_seq: pgarbor_common::CommitSeq(1),
        exported_snapshot: None,
    });
    slots_guard.insert("in_flight_tmp".to_string(), in_flight);
    drop(slots_guard);
    drop_thread.join().unwrap();

    assert!(
        unregistered_before_slot_lock,
        "SessionHandle::drop must call sessions().unregister before drop_temp_slots_for_session"
    );
    assert!(
        e.logical_slots().get_slot("in_flight_tmp").is_none(),
        "in-flight temporary slot must be dropped when session drop finishes"
    );
    let err = e
        .logical_slots()
        .create_slot_for_session(
            &e,
            &shared,
            &slot_opts("post_unregister_tmp", true),
            e.logical_change_log(),
            Some(Duration::from_millis(50)),
        )
        .unwrap_err();
    assert_eq!(err.sqlstate.code(), "55000");
    assert!(e.logical_slots().get_slot("post_unregister_tmp").is_none());
}

#[test]
fn max_replication_slots_enforces_53400() {
    let e = test_engine();
    let s = e.attach_session(&SessionRequest::embedded("main")).unwrap();
    let err0 = e
        .logical_slots()
        .create_slot_with_limit(&e, &s, &slot_opts("s0", false), e.logical_change_log(), Some(Duration::from_millis(50)), Some(0))
        .unwrap_err();
    assert_eq!(err0.sqlstate.code(), "53400");
    assert_eq!(err0.message, "all replication slots are in use");
    assert_eq!(err0.hint.as_deref(), Some("Free one or increase max_replication_slots."));

    e.logical_slots()
        .create_slot_with_limit(&e, &s, &slot_opts("s1", false), e.logical_change_log(), Some(Duration::from_millis(50)), Some(1))
        .unwrap();
    let err1 = e
        .logical_slots()
        .create_slot_for_session_with_limit(&e, s.shared(), &slot_opts("s2", false), e.logical_change_log(), Some(Duration::from_millis(50)), Some(1))
        .unwrap_err();
    assert_eq!(err1.sqlstate.code(), "53400");
    assert_eq!(err1.message, "all replication slots are in use");
}

#[test]
fn idle_replication_slot_timeout_invalidates_only_expired_inactive_slots() {
    let e = test_engine();
    let s = e.attach_session(&SessionRequest::embedded("main")).unwrap();
    let created = e
        .logical_slots()
        .create_slot(&e, &s, &slot_opts("idle_s", false), e.logical_change_log(), Some(Duration::from_millis(50)))
        .unwrap();
    let since = created.slot.inactive_since_ms.expect("inactive_since_ms set on create");
    assert_eq!(e.logical_slots().invalidate_idle_slots(since + 60_000, 0), 0);
    assert_eq!(e.logical_slots().invalidate_idle_slots(since + 4_999, 5), 0);
    assert_eq!(e.logical_slots().invalidate_idle_slots(since + 5_000, 5), 1);

    let inv = e.logical_slots().get_slot("idle_s").unwrap();
    assert_eq!(inv.invalidation, Some(SlotInvalidationCause::IdleTimeout));
    assert_eq!(inv.invalidation.unwrap().as_pg_str(), "idle_timeout");
    assert_eq!(inv.wal_status, SlotWalStatus::Lost);
    assert_eq!(inv.inactive_since_ms, None);

    // Active slot clears inactive_since_ms and is not invalidated by idle timeout.
    e.logical_slots()
        .create_slot(&e, &s, &slot_opts("active_s", false), e.logical_change_log(), Some(Duration::from_millis(50)))
        .unwrap();
    let start_opts = StartReplicationOptions {
        slot_name: "active_s".into(),
        start_lsn: 0,
        origin_filter: crate::logical_changes::OriginFilter::Any,
        session_id: s.id(),
        plugin_options: Vec::new(),
    };
    let (active, _) = e.logical_slots().start_replication(&start_opts, e.logical_change_log()).unwrap();
    assert_eq!(active.inactive_since_ms, None);
    assert_eq!(e.logical_slots().invalidate_idle_slots(since + 100_000, 5), 0);
    e.logical_slots().stop_replication("active_s", s.id()).unwrap();
    assert!(e.logical_slots().get_slot("active_s").unwrap().inactive_since_ms.is_some());
}
