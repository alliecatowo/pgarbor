use super::*;
use pgarbor_storage::{MemVfs, SyncMode};

fn opts() -> EngineOptions {
    EngineOptions { vfs: Some(Arc::new(MemVfs::new())), sync: SyncMode::Off, ..Default::default() }
}

fn engine() -> Arc<Engine> {
    Engine::create(Path::new("/t/test.pga"), &opts()).unwrap()
}

const DB: Oid = pgarbor_branches::POSTGRES_DATABASE_OID;

#[test]
fn create_then_open_same_vfs() {
    let o = opts();
    let p = Path::new("/t/a.pga");
    let e = Engine::create(p, &o).unwrap();
    e.create_branch("feature", &CreateSource::branch("main"), &CreateOptions::default()).unwrap();
    e.close().unwrap();
    drop(e);
    let e2 = Engine::open(p, &o).unwrap();
    assert!(e2.branches().get(&BranchRef::name("main")).is_ok());
    assert!(e2.branches().get(&BranchRef::name("feature")).is_ok());
}

#[test]
fn transaction_outliving_a_forced_reset_cannot_write_sequences() {
    use crate::sequence::{state::SequenceParams, store};
    let e = engine();
    let req = SessionRequest {
        branch: BranchRef::name("main"),
        database_oid: DB,
        database_name: "postgres".into(),
        user: "postgres".into(),
        authenticated_role: 10,
        application_name: String::new(),
        client_addr: None,
        client_port: None,
        server_addr: None,
        server_port: None,
        tls: None,
        cancel_key_len: 4,
        internal: false,
        autovacuum: false,
    };
    let session = e.attach_session(&req).unwrap();
    let params = SequenceParams {
        name: "s".into(),
        increment: 1,
        min_value: 1,
        max_value: 10,
        start: 1,
        cache: 1,
        cycle: false,
    };
    let mut txn = e.begin(&session, &TxnOptions::default()).unwrap();
    store::create(&mut txn, 16384, &params).unwrap();
    txn.commit().unwrap();
    e.create_snapshot(&BranchRef::name("main"), "new").unwrap();

    let mut stale = e.begin(&session, &TxnOptions::default()).unwrap();
    let force = BranchAdminOptions { force: true, ..Default::default() };
    let target = ResetTarget::Snapshot("new".into());
    e.reset_branch(&BranchRef::name("main"), &target, &ResetOptions::default(), &force).unwrap();
    let head = |e: &Engine| e.branches().get(&BranchRef::name("main")).unwrap().data_root;
    let before = head(&e);
    let err = store::nextval(&mut stale, 16384, &params).unwrap_err();
    assert_eq!(err.sqlstate.code(), "55000");
    assert_eq!(head(&e), before);
}

#[test]
fn a_database_operation_alone_is_committed() {
    const OTHER: Oid = 16400;
    let e = engine();
    let session = e.attach_session(&SessionRequest::embedded("main")).unwrap();
    let root = |e: &Engine| e.branches().get(&BranchRef::name("main")).unwrap().database_root(OTHER);

    for source in [crate::txn::DatabaseSource::Copy(DB), crate::txn::DatabaseSource::Fresh(Default::default())] {
        let mut txn = e.begin(&session, &TxnOptions::default()).unwrap();
        txn.create_database(OTHER, source).unwrap();
        let outcome = txn.commit().unwrap();
        assert!(matches!(outcome, crate::CommitOutcome::Committed { seq: Some(_) }), "{outcome:?}");
        assert!(root(&e).is_some(), "the database was not created");

        let mut txn = e.begin(&session, &TxnOptions::default()).unwrap();
        txn.drop_database(OTHER, "other", false).unwrap();
        txn.commit().unwrap();
        assert!(root(&e).is_none(), "the database was not dropped");
    }
}

#[test]
fn a_database_operation_is_refused_in_a_subtransaction() {
    const OTHER: Oid = 16400;
    let e = engine();
    let session = e.attach_session(&SessionRequest::embedded("main")).unwrap();
    let mut txn = e.begin(&session, &TxnOptions::default()).unwrap();
    txn.create_database(OTHER, crate::txn::DatabaseSource::Copy(DB)).unwrap();
    txn.commit().unwrap();
    let mut req = SessionRequest::embedded("main");
    req.database_oid = OTHER;
    req.database_name = "other".into();

    let block = TxnOptions { kind: crate::TxnKind::Explicit, ..Default::default() };
    let mut txn = e.begin(&session, &block).unwrap();
    txn.savepoint("s").unwrap();
    let err = txn.create_database(16401, crate::txn::DatabaseSource::Copy(DB)).unwrap_err();
    assert_eq!(err.sqlstate.code(), "25001");
    assert_eq!(err.message, "CREATE DATABASE cannot run inside a subtransaction");
    let other = e.attach_session(&req).unwrap();
    let err = txn.drop_database(OTHER, "other", true).unwrap_err();
    assert_eq!(err.sqlstate.code(), "25001");
    assert_eq!(err.message, "DROP DATABASE cannot run inside a subtransaction");
    // Refused before anything happened: the session lives and the gate is open.
    assert!(!other.interrupts().is_terminating());
    drop(e.attach_session(&req).unwrap());

    // Once the savepoint is gone the transaction can queue operations again.
    txn.release_savepoint("s").unwrap();
    txn.create_database(16401, crate::txn::DatabaseSource::Fresh(Default::default())).unwrap();
    txn.rollback().unwrap();
}

#[test]
fn a_failed_database_operation_keeps_the_earlier_ones_closed() {
    const OTHER: Oid = 16400;
    let e = engine();
    let session = e.attach_session(&SessionRequest::embedded("main")).unwrap();
    let mut txn = e.begin(&session, &TxnOptions::default()).unwrap();
    txn.create_database(OTHER, crate::txn::DatabaseSource::Copy(DB)).unwrap();
    txn.commit().unwrap();
    let mut req = SessionRequest::embedded("main");
    req.database_oid = OTHER;
    req.database_name = "other".into();
    let _busy = e.attach_session(&req).unwrap();

    let mut txn = e.begin(&session, &TxnOptions::default()).unwrap();
    txn.create_database(16401, crate::txn::DatabaseSource::Copy(DB)).unwrap();
    let err = txn.drop_database(OTHER, "other", false).unwrap_err();
    assert_eq!(err.sqlstate.code(), "55006");
    let err = txn.create_database(16402, crate::txn::DatabaseSource::Copy(OTHER)).unwrap_err();
    assert_eq!(err.sqlstate.code(), "55006");
    // The failed operations gave their gates back.
    drop(e.attach_session(&req).unwrap());

    let (sent, attached) = std::sync::mpsc::channel();
    let engine = Arc::clone(&e);
    let thread = std::thread::spawn(move || {
        sent.send(engine.attach_session(&SessionRequest::embedded("main")).map(drop)).unwrap();
    });
    // The template of the queued copy is still closed.
    assert!(attached.recv_timeout(std::time::Duration::from_millis(200)).is_err(), "attached during the copy");
    txn.rollback().unwrap();
    attached.recv().unwrap().unwrap();
    thread.join().unwrap();
}

#[test]
fn a_drop_admits_no_new_session_until_it_ends() {
    const DROPPED: Oid = 16400;
    let e = engine();
    let session = e.attach_session(&SessionRequest::embedded("main")).unwrap();
    let mut txn = e.begin(&session, &TxnOptions::default()).unwrap();
    txn.create_database(DROPPED, crate::txn::DatabaseSource::Copy(DB)).unwrap();
    txn.commit().unwrap();

    for commit in [false, true] {
        let mut txn = e.begin(&session, &TxnOptions::default()).unwrap();
        txn.drop_database(DROPPED, "doomed", false).unwrap();
        let (sent, attached) = std::sync::mpsc::channel();
        let engine = Arc::clone(&e);
        let thread = std::thread::spawn(move || {
            let mut req = SessionRequest::embedded("main");
            req.database_oid = DROPPED;
            req.database_name = "doomed".into();
            sent.send(engine.attach_session(&req).map(drop)).unwrap();
        });
        assert!(attached.recv_timeout(std::time::Duration::from_millis(200)).is_err(), "attached during the drop");
        if commit {
            txn.commit().unwrap();
            let err = attached.recv().unwrap().unwrap_err();
            assert_eq!(err.sqlstate.code(), "3D000");
            assert_eq!(err.message, "database \"doomed\" does not exist");
        } else {
            txn.rollback().unwrap();
            attached.recv().unwrap().unwrap();
        }
        thread.join().unwrap();
    }
}

#[test]
fn a_copy_admits_no_new_session_to_its_template_until_it_ends() {
    let e = engine();
    let session = e.attach_session(&SessionRequest::embedded("main")).unwrap();

    for (oid, commit) in [(16400, false), (16401, true)] {
        let mut txn = e.begin(&session, &TxnOptions::default()).unwrap();
        txn.create_database(oid, crate::txn::DatabaseSource::Copy(DB)).unwrap();
        let (sent, attached) = std::sync::mpsc::channel();
        let engine = Arc::clone(&e);
        let thread = std::thread::spawn(move || {
            sent.send(engine.attach_session(&SessionRequest::embedded("main")).map(drop)).unwrap();
        });
        assert!(attached.recv_timeout(std::time::Duration::from_millis(200)).is_err(), "attached during the copy");
        if commit {
            txn.commit().unwrap();
        } else {
            txn.rollback().unwrap();
        }
        attached.recv().unwrap().unwrap();
        thread.join().unwrap();
    }
}

#[test]
fn attach_unknown_branch() {
    let e = engine();
    let err = e.attach_session(&SessionRequest::embedded("nope")).unwrap_err();
    assert_eq!(err.sqlstate.code(), "42704");
}

#[test]
fn attach_closed_engine() {
    let e = engine();
    e.close().unwrap();
    let err = e.attach_session(&SessionRequest::embedded("main")).unwrap_err();
    assert_eq!(err.sqlstate.code(), "57P01");
}

#[test]
fn delete_with_other_session_is_55006() {
    let e = engine();
    e.create_branch("b", &CreateSource::branch("main"), &CreateOptions::default()).unwrap();
    let _s = e.attach_session(&SessionRequest::embedded("b")).unwrap();
    let err = e.delete_branch(&BranchRef::name("b"), &DeleteOptions::default(), &BranchAdminOptions::default()).unwrap_err();
    assert_eq!(err.sqlstate.code(), "55006");
    assert_eq!(err.detail.as_deref(), Some("There is 1 other session using the branch."));
}

#[test]
fn caller_is_excluded_from_count() {
    let e = engine();
    e.create_branch("b", &CreateSource::branch("main"), &CreateOptions::default()).unwrap();
    let s = e.attach_session(&SessionRequest::embedded("b")).unwrap();
    e.delete_branch(&BranchRef::name("b"), &DeleteOptions::default(), &BranchAdminOptions { force: false, caller: Some(s.id()) }).unwrap();
}

#[test]
fn force_delete_terminates_session() {
    let e = engine();
    e.create_branch("b", &CreateSource::branch("main"), &CreateOptions::default()).unwrap();
    let s = e.attach_session(&SessionRequest::embedded("b")).unwrap();
    e.delete_branch(&BranchRef::name("b"), &DeleteOptions::default(), &BranchAdminOptions { force: true, caller: None }).unwrap();
    let err = s.interrupts().check().unwrap_err();
    assert_eq!((err.sqlstate.code(), err.severity), ("57P01", pgarbor_common::Severity::Fatal));
}

#[test]
fn terminating_sessions_are_ignored() {
    let e = engine();
    e.create_branch("c", &CreateSource::branch("main"), &CreateOptions::default()).unwrap();
    e.attach_session(&SessionRequest::embedded("c")).unwrap().interrupts().request_terminate();
    e.delete_branch(&BranchRef::name("c"), &DeleteOptions::default(), &BranchAdminOptions::default()).unwrap();
}

#[test]
fn fresh_branch_head_equals_parent_root() {
    let e = engine();
    let main = e.branches().get(&BranchRef::name("main")).unwrap();
    let child = e.create_branch("f", &CreateSource::branch("main"), &CreateOptions::default()).unwrap();
    let (h_main, h_child) = (e.branch_head(&main.id, DB).unwrap(), e.branch_head(&child.id, DB).unwrap());
    assert_eq!((h_main.tree.root(), h_child.record.id, h_child.snapshot.commit_seq()), (h_child.tree.root(), child.id, h_child.tree.snapshot().commit_seq()));
}

#[test]
fn branch_head_errors() {
    let e = engine();
    let err = e.branch_head(&BranchId([9; 16]), DB).unwrap_err();
    assert_eq!(err.sqlstate.code(), "42704");
    let main = e.branches().get(&BranchRef::name("main")).unwrap();
    let err = e.branch_head(&main.id, 12345).unwrap_err();
    assert_eq!(err.sqlstate.code(), "3D000");
}

#[test]
fn rename_refreshes_session_branch_name() {
    let e = engine();
    e.create_branch("b", &CreateSource::branch("main"), &CreateOptions::default()).unwrap();
    let s = e.attach_session(&SessionRequest::embedded("b")).unwrap();
    e.rename_branch(&BranchRef::name("b"), "b2").unwrap();
    assert_eq!(s.shared().branch_name(), "b2");
}

#[test]
fn cancel_unknown_backend_is_false() {
    let e = engine();
    assert!(!e.cancel_backend(SessionId(424242)).unwrap());
    assert!(!e.terminate_backend(SessionId(424242)).unwrap());
    assert!(!e.cancel_request(424242, &[1, 2, 3, 4]).unwrap());
}

#[test]
fn cancel_and_terminate_backend() {
    let e = engine();
    let s = e.attach_session(&SessionRequest::embedded("main")).unwrap();
    assert!(e.cancel_backend(s.id()).unwrap());
    assert_eq!(s.interrupts().check().unwrap_err().sqlstate.code(), "57014");
    assert!(e.terminate_backend(s.id()).unwrap());
    assert_eq!(s.interrupts().check().unwrap_err().sqlstate.code(), "57P01");
}

#[test]
fn request_memory_log_handles_sessions_and_unknown_pids() {
    let e = engine();
    let s = e.attach_session(&SessionRequest::embedded("main")).unwrap();
    assert!(e.request_memory_log(s.id()));
    assert!(!e.request_memory_log(SessionId(424242)));
    #[cfg(not(target_arch = "wasm32"))]
    {
        // In-memory engine does not spawn a checkpointer thread.
        assert!(e.checkpointer_info().is_none());
        assert!(!e.request_memory_log(SessionId(CHECKPOINTER_PID)));
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn request_memory_log_accepts_live_checkpointer_pid() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cp.pga");
    let e = Engine::create(&path, &EngineOptions { sync: SyncMode::Off, ..Default::default() }).unwrap();
    let (cp_pid, _) = e.checkpointer_info().expect("file-backed engine runs checkpointer");
    assert_eq!(cp_pid, CHECKPOINTER_PID);
    assert!(e.request_memory_log(SessionId(cp_pid)));
    assert!(!e.request_memory_log(SessionId(cp_pid - 10)));
    e.close().unwrap();
    assert!(!e.request_memory_log(SessionId(cp_pid)));
}

#[test]
fn branch_cache_and_session_sync_override_stay_exact() {
    let e = engine();
    let main = e.branches().get(&BranchRef::name("main")).unwrap();
    assert_eq!(e.branch_info(&main.id, DB).unwrap(), (main.name.clone(), main.generation));
    // Second call hits branch_cache on the same CommitSeq.
    let h1 = e.branch_head(&main.id, DB).unwrap();
    let h2 = e.branch_head(&main.id, DB).unwrap();
    assert_eq!(h1.record.id, h2.record.id);
    assert_eq!(h1.record.generation, h2.record.generation);

    let s = e.attach_session(&SessionRequest::embedded("main")).unwrap();
    assert_eq!(e.session_synchronous_commit(s.id()), crate::durability::SynchronousCommit::On);
    assert!(!e.has_session_sync_override.load(Ordering::Acquire));
    e.set_session_synchronous_commit(s.id(), crate::durability::SynchronousCommit::Off);
    assert!(e.has_session_sync_override.load(Ordering::Acquire));
    assert_eq!(e.session_synchronous_commit(s.id()), crate::durability::SynchronousCommit::Off);
    e.clear_session_synchronous_commit(s.id());
    assert!(!e.has_session_sync_override.load(Ordering::Acquire));
    assert_eq!(e.session_synchronous_commit(s.id()), crate::durability::SynchronousCommit::On);
    assert!(e.flush_checkpoint_if_needed().is_ok());
}

#[test]
fn pre_reclaim_snapshot_blocks_reclaim_punch_until_dropped() {
    let e = engine();
    let main = e.branches().get(&BranchRef::name("main")).unwrap();
    let head = e.branch_head(&main.id, DB).unwrap();
    assert!(head.pin.is_none());

    let skipped = e.reclaim_punch(1_000_000).unwrap();
    assert_eq!(skipped.skipped_reason.as_deref(), Some("pre-reclaim snapshot still active"));

    drop(head);
    assert!(!e.has_active_pre_reclaim_snapshot());
}

#[test]
fn flush_logical_committed_excludes_prepared_xids() {
    use crate::logical_changes::{LogicalChangeKind::Message, OriginFilter::Any};
    let e = engine();
    let main = e.branches().get(&BranchRef::name("main")).unwrap();
    let s = e.attach_session(&SessionRequest::embedded("main")).unwrap();
    let mut opts = crate::logical_slots::CreateSlotOptions::new("s1", "pgoutput");
    (opts.temporary, opts.two_phase, opts.export_snapshot) = (true, true, false);
    e.logical_slots().create_slot_with_snapshot(&e, &s, &opts, e.logical_change_log(), Some(std::time::Duration::from_secs(1))).unwrap();
    let mut txn = e.begin(&s, &TxnOptions::default()).unwrap();
    txn.begin_statement().unwrap();
    txn.kv("INSERT").put(b"k", b"v").unwrap();
    let xid = txn.request_xid().0;
    e.record_logical_change(s.id(), main.id, DB, xid, None, Message { transactional: true, prefix: "p".into(), content: b"hello".to_vec() });
    txn.prepare_two_phase("g_log", 10, 4).unwrap();
    e.flush_logical_committed();
    assert!(e.logical_change_log().commits_since(main.id, DB, 0, Any).is_empty(), "prepared txn must not be flushed before COMMIT PREPARED");
    e.finish_prepared("g_log", true).unwrap();
    e.flush_logical_committed();
    assert_eq!(e.logical_change_log().commits_since(main.id, DB, 0, Any).len(), 1);
}

#[test]
fn compact_bumps_all_page_generation_keys_atomically() {
    use pgarbor_common::KvRead;
    let e = engine();
    let read_u64 = || e.container().snapshot().directory().get(b"Mpage_generation").unwrap().map_or(0, |b| u64::from_le_bytes(b.try_into().unwrap()));
    let read_bkp = || pgarbor_storage::backup::read_source_identity(&e.container().snapshot()).unwrap();
    e.compact(&CompactOptions::default()).unwrap();
    e.compact(&CompactOptions::default()).unwrap();
    assert_eq!((read_bkp().unwrap().page_generation, read_u64()), (2, 2));
    assert_eq!(e.record_file_identity().unwrap().page_generation, 2);
    e.compact(&CompactOptions::default()).unwrap();
    assert_eq!(directory::file_identity(&e.container().snapshot().directory()).unwrap().unwrap().page_generation, 3);
    let bkp = read_bkp().unwrap();
    assert_eq!((bkp.page_generation, bkp.db_uuid, bkp.lineage.len(), bkp.lineage[0].writer_id, read_u64()), (3, e.container().db_uuid(), 1, bkp.writer_id, 3));
    assert!(e.reset_branch_at(&BranchRef::name("main"), &history::HistoryTarget::TimeUs(1), &ResetOptions::default(), &BranchAdminOptions::default(), 1).is_err());
    assert!(!e.has_history_reclaim.load(Ordering::SeqCst));
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn micro_wal_record_file_identity_reclaim_close_reopen() {
    use pgarbor_common::KvRead;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("wal_ident.pga");
    let wal_path = pgarbor_storage::wal::wal_path_for(&path);
    let opts = EngineOptions { sync: SyncMode::Full, micro_wal: true, ..Default::default() };
    let e = Engine::create(&path, &opts).unwrap();
    let s = e.attach_session(&SessionRequest::embedded("main")).unwrap();

    let mut t1 = e.begin(&s, &TxnOptions::default()).unwrap();
    t1.begin_statement().unwrap();
    t1.kv("INSERT").put(b"k1", b"v1").unwrap();
    t1.commit().unwrap();
    assert!(e.container().has_pending_durable());

    let rec = e.record_file_identity().unwrap();
    assert_eq!(rec.page_generation, 1);
    assert_eq!(e.container().wal_page_generation(), 1);

    let mut t2 = e.begin(&s, &TxnOptions::default()).unwrap();
    t2.begin_statement().unwrap();
    t2.kv("INSERT").put(b"k2", b"v2").unwrap();
    t2.commit().unwrap();
    assert!(e.container().has_pending_durable());

    // reclaim_report must flush pending WAL commits before inspecting snapshot.
    let _rep = e.reclaim_report(1_000_000).unwrap();
    assert!(!e.container().has_pending_durable());

    let mut t3 = e.begin(&s, &TxnOptions::default()).unwrap();
    t3.begin_statement().unwrap();
    t3.kv("INSERT").put(b"k3", b"v3").unwrap();
    t3.commit().unwrap();
    assert!(e.container().has_pending_durable());

    // Engine::close atomically flushes, detaches, and unlinks <path>.wal.
    drop(s);
    e.close().unwrap();
    drop(e);
    assert!(!wal_path.exists());

    let e2 = Engine::open(&path, &opts).unwrap();
    assert_eq!(e2.container().wal_page_generation(), 1);
    let s2 = e2.attach_session(&SessionRequest::embedded("main")).unwrap();
    let mut r = e2.begin(&s2, &TxnOptions::default()).unwrap();
    r.begin_statement().unwrap();
    assert_eq!(r.kv("SELECT").get(b"k1").unwrap(), Some(b"v1".to_vec()));
    assert_eq!(r.kv("SELECT").get(b"k2").unwrap(), Some(b"v2".to_vec()));
    assert_eq!(r.kv("SELECT").get(b"k3").unwrap(), Some(b"v3".to_vec()));
    r.rollback().unwrap();
    e2.close().unwrap();
}
