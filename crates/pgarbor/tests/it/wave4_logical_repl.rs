//! Wave 4E integration tests: logical change stream, slot lifecycle, in-flight writer wait,
//! snapshot export, `max_slot_wal_keep_size` invalidation, branch-reset invalidation, origin
//! filtering, and copied/forked branch detection (`docs/design/next-generation.md` §6, R3/R4).

use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use pgarbor_branches::{BranchRef, CreateOptions, CreateSource, DetachOptions, ResetOptions, ResetTarget};
use pgarbor_common::{BranchId, CommitSeq, KvRead, KvWrite, MemKv};
use pgarbor_core::logical_changes::{
    commit_lsn_for_seq, decode_commit_record, encode_commit_record, load_commit_records,
    persist_commit_record, unix_ms_to_pg_us, LogicalChangeKind, LogicalChangeLog,
    LogicalChangeRecorder, LogicalColumn, LogicalColumnValue, LogicalOriginMeta, LogicalRelation,
    LogicalReplicaIdentity, LogicalTuple, OriginFilter, WalLevel,
};
use pgarbor_core::logical_slots::{
    decode_slots, encode_slots, inspect_branch_origin, validate_slot_name, CreateSlotOptions,
    LogicalSlotManager, SlotInvalidationCause, SlotWalStatus, StartReplicationOptions,
};
use pgarbor_core::{Engine, EngineOptions, IsolationLevel, SessionRequest, TxnKind, TxnOptions};
use pgarbor_storage::SyncMode;
use tempfile::tempdir;

fn test_engine() -> (tempfile::TempDir, Arc<Engine>) {
    let dir = tempdir().unwrap();
    let path = dir.path().join("repl.pga");
    let engine = Engine::create(
        &path,
        &EngineOptions { sync: SyncMode::Off, ..Default::default() },
    )
    .unwrap();
    (dir, engine)
}

fn sample_rel(rel_id: u32, name: &str) -> LogicalRelation {
    LogicalRelation {
        rel_id,
        namespace: "public".to_owned(),
        name: name.to_owned(),
        replica_identity: LogicalReplicaIdentity::Default,
        columns: vec![
            LogicalColumn {
                attnum: 1,
                name: "id".to_owned(),
                type_oid: 23,
                type_mod: -1,
                is_key: true,
                dropped: false,
            },
            LogicalColumn {
                attnum: 2,
                name: "val".to_owned(),
                type_oid: 25,
                type_mod: -1,
                is_key: false,
                dropped: false,
            },
        ],
    }
}

#[test]
fn ordered_per_commit_change_stream_and_savepoint_rollback() {
    let branch = BranchId([1; 16]);
    let db = 5;

    // Non-logical wal_level records nothing.
    let mut rec_replica = LogicalChangeRecorder::new(WalLevel::Replica, branch, db, 10);
    rec_replica.record_insert(
        Some(sample_rel(16384, "t")),
        16384,
        LogicalTuple::new(vec![
            LogicalColumnValue::Text("1".to_owned()),
            LogicalColumnValue::Text("a".to_owned()),
        ]),
    );
    assert!(rec_replica.is_empty());
    assert!(rec_replica.finish_commit(CommitSeq(1), 0).is_none());

    // wal_level = logical records ordered Relation + INSERT + UPDATE + DELETE + TRUNCATE.
    let mut rec = LogicalChangeRecorder::new(WalLevel::Logical, branch, db, 11);
    rec.record_insert(
        Some(sample_rel(16384, "t")),
        16384,
        LogicalTuple::new(vec![
            LogicalColumnValue::Text("1".to_owned()),
            LogicalColumnValue::Text("one".to_owned()),
        ]),
    );
    // Duplicate schema for same relation is suppressed.
    rec.record_update(
        Some(sample_rel(16384, "t")),
        16384,
        Some(LogicalTuple::new(vec![LogicalColumnValue::Text("1".to_owned())])),
        None,
        LogicalTuple::new(vec![
            LogicalColumnValue::Text("1".to_owned()),
            LogicalColumnValue::UnchangedToast,
        ]),
    );

    // Savepoint rollback drops events recorded inside the rolled-back subtransaction.
    let sp = rec.savepoint();
    rec.record_insert(
        Some(sample_rel(16385, "u")),
        16385,
        LogicalTuple::new(vec![
            LogicalColumnValue::Text("9".to_owned()),
            LogicalColumnValue::Text("abort".to_owned()),
        ]),
    );
    rec.rollback_to(sp);

    // Re-emitting relation 16385 after rollback must emit its Relation message again.
    rec.record_delete(
        Some(sample_rel(16385, "u")),
        16385,
        Some(LogicalTuple::new(vec![LogicalColumnValue::Text("9".to_owned())])),
        None,
    );
    rec.record_truncate(vec![], vec![16384, 16385], true, true);

    let commit = rec.finish_commit(CommitSeq(5), unix_ms_to_pg_us(1_700_000_000_000)).unwrap();
    assert_eq!(commit.lsn, commit_lsn_for_seq(CommitSeq(5)));
    assert_eq!(commit.end_lsn, commit.lsn + 4096);
    assert_eq!(commit.changes.len(), 6);
    assert!(matches!(commit.changes[0].kind, LogicalChangeKind::Relation(_)));
    assert!(matches!(commit.changes[1].kind, LogicalChangeKind::Insert { rel_id: 16384, .. }));
    assert!(matches!(commit.changes[2].kind, LogicalChangeKind::Update { rel_id: 16384, .. }));
    assert!(matches!(commit.changes[3].kind, LogicalChangeKind::Relation(_)));
    assert!(matches!(commit.changes[4].kind, LogicalChangeKind::Delete { rel_id: 16385, .. }));
    assert!(matches!(
        commit.changes[5].kind,
        LogicalChangeKind::Truncate { cascade: true, restart_identity: true, .. }
    ));

    // Persistence codec round-trip + corruption detection.
    let encoded = encode_commit_record(&commit).unwrap();
    let decoded = decode_commit_record(&encoded).unwrap();
    assert_eq!(decoded, commit);

    let mut bad = encoded.clone();
    if let Some(last) = bad.last_mut() {
        *last ^= 0x55;
    }
    assert_eq!(decode_commit_record(&bad).unwrap_err().sqlstate.code(), "XX001");

    let mut kv = MemKv::default();
    persist_commit_record(&mut kv, &commit).unwrap();
    let loaded = load_commit_records(&kv, branch, db).unwrap();
    assert_eq!(loaded, vec![commit]);
}

#[test]
fn slot_lifecycle_validation_and_origin_filtering() {
    let (_dir, engine) = test_engine();
    let session = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
    let log = LogicalChangeLog::new();
    let slots = LogicalSlotManager::new();

    assert_eq!(validate_slot_name("BAD-NAME").unwrap_err().sqlstate.code(), "42602");
    assert_eq!(validate_slot_name("").unwrap_err().sqlstate.code(), "42602");

    // Requires wal_level = logical.
    let mut bad_wal = CreateSlotOptions::new("sub_a", "pgoutput");
    bad_wal.wal_level = WalLevel::Replica;
    assert_eq!(
        slots.create_slot(&engine, &session, &bad_wal, &log, None).unwrap_err().sqlstate.code(),
        "55000"
    );

    // Rejects disallowed output plugin.
    let mut bad_plugin = CreateSlotOptions::new("sub_a", "evil_plugin");
    bad_plugin.export_snapshot = false;
    assert_eq!(
        slots.create_slot(&engine, &session, &bad_plugin, &log, None).unwrap_err().sqlstate.code(),
        "42501"
    );

    let mut opts = CreateSlotOptions::new("sub_a", "pgoutput");
    opts.export_snapshot = false;
    opts.temporary = true;
    let created = slots.create_slot(&engine, &session, &opts, &log, None).unwrap();
    let start_lsn = created.consistent_point_lsn;

    // Duplicate slot rejected.
    assert_eq!(
        slots.create_slot(&engine, &session, &opts, &log, None).unwrap_err().sqlstate.code(),
        "42710"
    );

    let branch = session.shared().branch;
    let db = session.shared().database_oid;
    let base_seq = created.slot.consistent_commit_seq.0;

    // Local commit (origin = None).
    let mut r1 = LogicalChangeRecorder::new(WalLevel::Logical, branch, db, 20);
    r1.record_insert(
        Some(sample_rel(16384, "t")),
        16384,
        LogicalTuple::new(vec![LogicalColumnValue::Text("1".to_owned())]),
    );
    let c1 = r1.finish_commit(CommitSeq(base_seq + 1), 100).unwrap();
    let c1_end = log.append(c1).unwrap();

    // Remote commit stamped with origin 7 (must be skipped by OriginFilter::None and ExcludeOrigin(7)).
    let mut r2 = LogicalChangeRecorder::new(WalLevel::Logical, branch, db, 21);
    r2.set_origin(Some(LogicalOriginMeta {
        origin_id: 7,
        origin_name: "pg_16400".to_owned(),
        origin_lsn: 0x9000,
        origin_timestamp_us: 200,
    }));
    r2.record_insert(
        None,
        16384,
        LogicalTuple::new(vec![LogicalColumnValue::Text("2".to_owned())]),
    );
    let c2 = r2.finish_commit(CommitSeq(base_seq + 2), 200).unwrap();
    log.append(c2).unwrap();

    let (_, filtered) = slots
        .start_replication(
            &StartReplicationOptions {
                slot_name: "sub_a".to_owned(),
                start_lsn,
                origin_filter: OriginFilter::None,
                session_id: session.id(),
                plugin_options: Vec::new(),
            },
            &log,
        )
        .unwrap();
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].xid, 20);

    // Another session cannot drop an active slot.
    let other = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
    assert_eq!(slots.drop_slot("sub_a", Some(other.id())).unwrap_err().sqlstate.code(), "55006");

    let updated = slots.advance_confirmed_flush("sub_a", c1_end, Some(c1_end)).unwrap();
    assert_eq!(updated.confirmed_flush_lsn, c1_end);
    // Regression attempt does not move LSN backward.
    let updated2 = slots.advance_confirmed_flush("sub_a", 0, Some(0)).unwrap();
    assert_eq!(updated2.confirmed_flush_lsn, c1_end);

    slots.stop_replication("sub_a", session.id()).unwrap();
    let encoded_slots = encode_slots(&slots.list_slots(None)).unwrap();
    assert_eq!(decode_slots(&encoded_slots).unwrap().len(), 1);
    assert_eq!(slots.drop_temp_slots_for_session(session.id()), vec!["sub_a"]);
    assert_eq!(slots.drop_slot("sub_a", None).unwrap_err().sqlstate.code(), "42704");
}

#[test]
fn create_slot_waits_for_inflight_writer_and_exports_consistent_snapshot() {
    let (_dir, engine) = test_engine();
    let writer_session = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
    let slot_session = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
    let importer_session = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
    let log = Arc::new(LogicalChangeLog::new());
    let slots = Arc::new(LogicalSlotManager::new());

    // Begin an in-flight write transaction and assign its XID via a real KV write.
    let mut writer_txn = engine
        .begin(
            &writer_session,
            &TxnOptions { kind: TxnKind::Explicit, isolation: IsolationLevel::ReadCommitted, ..Default::default() },
        )
        .unwrap();
    writer_txn.begin_statement().unwrap();
    {
        let mut kv = writer_txn.kv("INSERT");
        kv.put(b"\x00\x00\x40\x00\x00\x00\x00\x00\x00\x00\x00\x01", b"before_slot").unwrap();
    }

    let engine_bg = Arc::clone(&engine);
    let slots_bg = Arc::clone(&slots);
    let log_bg = Arc::clone(&log);
    let t0 = Instant::now();
    let handle = thread::spawn(move || {
        let mut opts = CreateSlotOptions::new("wait_slot", "pgoutput");
        opts.export_snapshot = true;
        slots_bg.create_slot_with_snapshot(
            &engine_bg,
            &slot_session,
            &opts,
            &log_bg,
            Some(Duration::from_secs(5)),
        )
    });

    // Hold the writer open briefly so create_slot genuinely blocks waiting for it.
    thread::sleep(Duration::from_millis(40));
    writer_txn.commit().unwrap();
    slots.notify_writer_finished();

    let created = handle.join().unwrap().unwrap();
    assert!(t0.elapsed() >= Duration::from_millis(35));
    let snap_id = created.result.snapshot_name.clone().expect("exported snapshot id");

    // A later write committed after slot creation must NOT appear in the exported snapshot.
    let mut later_txn = engine
        .begin(
            &writer_session,
            &TxnOptions { kind: TxnKind::Implicit, isolation: IsolationLevel::ReadCommitted, ..Default::default() },
        )
        .unwrap();
    later_txn.begin_statement().unwrap();
    {
        let mut kv = later_txn.kv("INSERT");
        kv.put(b"\x00\x00\x40\x00\x00\x00\x00\x00\x00\x00\x00\x02", b"after_slot").unwrap();
    }
    later_txn.commit().unwrap();

    // Import the slot's exported snapshot and verify exact consistent visibility.
    let mut importer = engine
        .begin(
            &importer_session,
            &TxnOptions {
                kind: TxnKind::Explicit,
                isolation: IsolationLevel::RepeatableRead,
                read_only: true,
                ..Default::default()
            },
        )
        .unwrap();
    importer.import_snapshot(&snap_id).unwrap();
    {
        let kv = importer.kv("SELECT");
        assert_eq!(
            kv.get(b"\x00\x00\x40\x00\x00\x00\x00\x00\x00\x00\x00\x01").unwrap().as_deref(),
            Some(b"before_slot".as_slice())
        );
        assert_eq!(
            kv.get(b"\x00\x00\x40\x00\x00\x00\x00\x00\x00\x00\x00\x02").unwrap(),
            None
        );
    }
    importer.rollback().unwrap();
    if let Some(owner) = created.snapshot_owner {
        owner.rollback().unwrap();
    }
}

#[test]
fn max_slot_wal_keep_size_and_branch_reset_invalidation() {
    let (_dir, engine) = test_engine();
    let session = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
    let log = LogicalChangeLog::new();
    let slots = LogicalSlotManager::new();

    let mut opts = CreateSlotOptions::new("cap_slot", "pgoutput");
    opts.export_snapshot = false;
    let created = slots.create_slot(&engine, &session, &opts, &log, None).unwrap();
    let branch = session.shared().branch;
    let db = session.shared().database_oid;
    let base_seq = created.slot.consistent_commit_seq.0;

    let mut rec = LogicalChangeRecorder::new(WalLevel::Logical, branch, db, 50);
    rec.record_insert(
        Some(sample_rel(16384, "big")),
        16384,
        LogicalTuple::new(vec![LogicalColumnValue::Text("x".repeat(256))]),
    );
    let commit = rec.finish_commit(CommitSeq(base_seq + 1), 1000).unwrap();
    let bytes = commit.encoded_bytes as i64;
    log.append(commit).unwrap();

    // At exact cap: Extended, still valid.
    assert!(slots.enforce_max_slot_wal_keep_size(bytes, &log).is_empty());
    assert_eq!(slots.get_slot("cap_slot").unwrap().wal_status, SlotWalStatus::Extended);

    // Below cap: Lost / WalRemoved, refuses START_REPLICATION.
    let inv = slots.enforce_max_slot_wal_keep_size(bytes - 1, &log);
    assert_eq!(inv, vec![("cap_slot".to_owned(), SlotInvalidationCause::WalRemoved)]);
    let err = slots
        .start_replication(
            &StartReplicationOptions {
                slot_name: "cap_slot".to_owned(),
                start_lsn: 0,
                origin_filter: OriginFilter::Any,
                session_id: session.id(),
                plugin_options: Vec::new(),
            },
            &log,
        )
        .unwrap_err();
    assert_eq!(err.sqlstate.code(), "55000");

    // Branch reset invalidates slots and clears branch change log.
    let snap_branch = engine
        .create_branch("feat", &CreateSource::branch("main"), &CreateOptions::default())
        .unwrap();
    let feat_session = engine.attach_session(&SessionRequest::embedded("feat")).unwrap();
    let mut feat_opts = CreateSlotOptions::new("feat_slot", "pgoutput");
    feat_opts.export_snapshot = false;
    slots.create_slot(&engine, &feat_session, &feat_opts, &log, None).unwrap();
    drop(feat_session);

    let mut feat_rec = LogicalChangeRecorder::new(WalLevel::Logical, snap_branch.id, db, 60);
    feat_rec.record_insert(
        Some(sample_rel(16384, "t")),
        16384,
        LogicalTuple::new(vec![LogicalColumnValue::Text("1".to_owned())]),
    );
    log.append(feat_rec.finish_commit(CommitSeq(base_seq + 2), 1100).unwrap()).unwrap();

    // Resetting the branch bumps its generation; check_branch_generation invalidates stale slots.
    let before = engine.branch_head(&snap_branch.id, db).unwrap().record.generation;
    engine
        .reset_branch(
            &BranchRef::name("feat"),
            &ResetTarget::ForkPoint,
            &ResetOptions::default(),
            &pgarbor_core::BranchAdminOptions { force: true, caller: None },
        )
        .unwrap();
    let after = engine.branch_head(&snap_branch.id, db).unwrap().record.generation;
    assert_ne!(before, after);
    assert_eq!(slots.check_branch_generation(snap_branch.id, after, &log), vec!["feat_slot"]);
    let invalidated = slots.get_slot("feat_slot").unwrap();
    assert_eq!(invalidated.invalidation, Some(SlotInvalidationCause::BranchReset));
    assert_eq!(invalidated.wal_status, SlotWalStatus::Lost);
    assert_eq!(log.commit_count(snap_branch.id, db), 0);
}

#[test]
fn inspect_branch_origin_detects_forked_and_exported_copies() {
    let (dir, engine) = test_engine();
    let main_id = engine.branches().get(&BranchRef::name("main")).unwrap().id;
    let main_status = inspect_branch_origin(&engine, main_id).unwrap();
    assert!(!main_status.has_parent);
    assert!(!main_status.is_exported_copy);

    let fork = engine
        .create_branch("forked", &CreateSource::branch("main"), &CreateOptions::default())
        .unwrap();
    let fork_status = inspect_branch_origin(&engine, fork.id).unwrap();
    assert!(fork_status.has_parent);
    assert!(!fork_status.is_exported_copy);

    let export_path = dir.path().join("exported.pga");
    engine
        .export_branch(&BranchRef::name("forked"), &export_path, &DetachOptions::default())
        .unwrap();
    let exported = Engine::open(
        &export_path,
        &EngineOptions { sync: SyncMode::Off, ..Default::default() },
    )
    .unwrap();
    let exp_branches = exported.branches().list(false).unwrap();
    let exp_id = exp_branches[0].id;
    let exp_status = inspect_branch_origin(&exported, exp_id).unwrap();
    assert!(exp_status.is_exported_copy);
    assert_ne!(exp_status.db_uuid, main_status.db_uuid);
}
