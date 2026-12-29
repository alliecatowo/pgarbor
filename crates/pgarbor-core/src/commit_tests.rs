use super::*;

#[test]
fn describe() {
    assert_eq!(describe_commit(None), "committed (no changes)");
    assert_eq!(describe_commit(Some(CommitSeq(7))), "committed at 7");
}

#[test]
fn sequence_keys_extracted() {
    let mut k = SpaceId::SEQUENCES.prefix().to_vec();
    k.extend_from_slice(&16400u32.to_be_bytes());
    let other = vec![0u8, 0, 0, 1, 0, 0, 0, 9];
    let short = vec![0u8, 0, 0, 2];
    let keys = [k, other, short];
    assert_eq!(sequence_relids(keys.iter()), vec![16400]);
}

#[test]
fn own_stats_stamp_key_matches_common_and_split_skips_partition() {
    assert_eq!(
        OWN_STATS_STAMP_KEY.as_slice(),
        pgarbor_common::stats_keys::own_stats_stamp_key().as_slice()
    );
    let mut local_only = BTreeMap::new();
    local_only.insert(b"local".to_vec(), Some(b"1".to_vec()));
    let (shared, local) = split_shared_and_local(5, local_only);
    assert!(shared.is_empty());
    assert_eq!(local.len(), 1);
}

#[test]
fn logical_commit_reservation_prevents_out_of_order_wedge_and_loss() {
    use crate::engine::Engine;
    use crate::logical_changes::{LogicalChangeKind::Message, OriginFilter::Any};
    use crate::options::{EngineOptions, SessionRequest};
    use pgarbor_branches::BranchRef;
    use pgarbor_storage::MemVfs;
    use std::path::Path;

    let opts = EngineOptions { vfs: Some(Arc::new(MemVfs::new())), ..EngineOptions::default() };
    let e = Engine::create(Path::new("/logical-ooo.pga"), &opts).unwrap();
    let main = e.branches().get(&BranchRef::name("main")).unwrap();
    let s = e.attach_session(&SessionRequest::embedded("main")).unwrap();
    let mut sopts = crate::logical_slots::CreateSlotOptions::new("ooo", "pgoutput");
    (sopts.temporary, sopts.export_snapshot) = (true, false);
    e.logical_slots().create_slot_with_snapshot(&e, &s, &sopts, e.logical_change_log(), Some(std::time::Duration::from_secs(1))).unwrap();

    let (xid_a, xid_b) = (100u64, 101u64);
    let (seq_a, seq_b) = (CommitSeq(10), CommitSeq(11));
    e.record_logical_change(s.id(), main.id, 5, xid_a, None, Message { transactional: true, prefix: "a".into(), content: b"first".to_vec() });
    e.record_logical_change(s.id(), main.id, 5, xid_b, None, Message { transactional: true, prefix: "b".into(), content: b"second".to_vec() });

    // Both reserve under the writer lock before releasing it.
    e.reserve_logical_commit(xid_a, seq_a);
    e.reserve_logical_commit(xid_b, seq_b);

    // Txn B (seq 11) completes durability registration and flushes BEFORE Txn A (seq 10).
    e.record_logical_committed(xid_b, seq_b);
    e.flush_logical_committed_checked().unwrap();
    assert!(e.logical_change_log().commits_since(main.id, 5, 0, Any).is_empty(), "seq 11 must wait for in-flight seq 10");

    // Txn A completes; next flush appends both in strict order (10 then 11) with no wedge or loss.
    e.record_logical_committed(xid_a, seq_a);
    e.flush_logical_committed_checked().unwrap();
    let commits = e.logical_change_log().commits_since(main.id, 5, 0, Any);
    let seqs: Vec<u64> = commits.iter().map(|r| r.commit_seq.0).collect();
    assert_eq!(seqs, vec![10, 11]);
}

#[test]
fn twophase_resolved_logical_outcome_handles_rollback_and_no_double_record() {
    use crate::engine::Engine;
    use crate::logical_changes::{LogicalChangeKind::Message, OriginFilter::Any};
    use crate::options::{EngineOptions, SessionRequest};
    use crate::types::TxnOptions;
    use pgarbor_branches::BranchRef;
    use pgarbor_common::KvWrite;
    use pgarbor_storage::MemVfs;
    use std::path::Path;

    let opts = EngineOptions { vfs: Some(Arc::new(MemVfs::new())), ..EngineOptions::default() };
    let e = Engine::create(Path::new("/twophase-logical.pga"), &opts).unwrap();
    let main = e.branches().get(&BranchRef::name("main")).unwrap();
    let s = e.attach_session(&SessionRequest::embedded("main")).unwrap();
    let mut sopts = crate::logical_slots::CreateSlotOptions::new("tp", "pgoutput");
    (sopts.temporary, sopts.two_phase, sopts.export_snapshot) = (true, true, false);
    e.logical_slots().create_slot_with_snapshot(&e, &s, &sopts, e.logical_change_log(), Some(std::time::Duration::from_secs(1))).unwrap();

    // RolledBack outcome from resolve must discard logical changes, never mark committed.
    let xid_rb = 500u64;
    e.record_logical_change(s.id(), main.id, 5, xid_rb, None, Message { transactional: true, prefix: "rb".into(), content: b"no".to_vec() });
    e.record_resolved_logical(xid_rb, &Ok(CommitOutcome::RolledBack));
    e.flush_logical_committed_checked().unwrap();
    assert!(e.logical_change_log().commits_since(main.id, 5, 0, Any).is_empty());

    // Committed outcome from resolve must NOT call record_logical_committed a second time.
    let xid_cm = 501u64;
    e.record_logical_change(s.id(), main.id, 5, xid_cm, None, Message { transactional: true, prefix: "cm".into(), content: b"ok".to_vec() });
    e.record_resolved_logical(xid_cm, &Ok(CommitOutcome::Committed { seq: Some(CommitSeq(7)) }));
    e.flush_logical_committed_checked().unwrap();
    assert!(e.logical_change_log().commits_since(main.id, 5, 0, Any).is_empty());

    // Real COMMIT PREPARED records exactly once (inside txn.commit()) and flushes cleanly.
    let mut txn = e.begin(&s, &TxnOptions::default()).unwrap();
    txn.begin_statement().unwrap();
    txn.kv("INSERT").put(b"k", b"v").unwrap();
    let xid = txn.request_xid().0;
    e.record_logical_change(s.id(), main.id, 5, xid, None, Message { transactional: true, prefix: "ok".into(), content: b"yes".to_vec() });
    txn.prepare_two_phase("g_ok", 10, 4).unwrap();
    e.finish_prepared("g_ok", true).unwrap();
    e.flush_logical_committed_checked().unwrap();
    assert_eq!(e.logical_change_log().commits_since(main.id, 5, 0, Any).len(), 1);
}

#[test]
fn slot_drop_mid_commit_and_reserve_guard_prevent_leaks() {
    use crate::engine::Engine;
    use crate::logical_changes::LogicalChangeKind::Message;
    use crate::options::{EngineOptions, SessionRequest};
    use pgarbor_branches::BranchRef;
    use pgarbor_storage::MemVfs;
    use std::path::Path;

    let opts = EngineOptions { vfs: Some(Arc::new(MemVfs::new())), ..EngineOptions::default() };
    let e = Engine::create(Path::new("/logical-leak.pga"), &opts).unwrap();
    let main = e.branches().get(&BranchRef::name("main")).unwrap();
    let s = e.attach_session(&SessionRequest::embedded("main")).unwrap();
    let mut sopts = crate::logical_slots::CreateSlotOptions::new("dropme", "pgoutput");
    (sopts.temporary, sopts.export_snapshot) = (true, false);
    e.logical_slots().create_slot_with_snapshot(&e, &s, &sopts, e.logical_change_log(), Some(std::time::Duration::from_secs(1))).unwrap();

    // Reserve XID 200, drop the slot mid-commit, then record_logical_committed must clean both maps.
    let xid = 200u64;
    e.record_logical_change(s.id(), main.id, 5, xid, None, Message { transactional: true, prefix: "m".into(), content: b"x".to_vec() });
    assert!(e.reserve_logical_commit(xid, CommitSeq(10)));
    e.logical_slots().drop_slot("dropme", Some(s.id())).unwrap();
    e.record_logical_committed(xid, CommitSeq(10));
    assert!(e.logical_pending.lock().unwrap().is_empty());
    assert!(e.logical_committed.lock().unwrap().is_empty());

    // Re-add slot; verify orphaned reservation without pending is pruned by flush_logical_committed_checked
    // and does not wedge a subsequent committed txn at higher commit_seq.
    let mut sopts2 = crate::logical_slots::CreateSlotOptions::new("keep", "pgoutput");
    (sopts2.temporary, sopts2.export_snapshot) = (true, false);
    e.logical_slots().create_slot_with_snapshot(&e, &s, &sopts2, e.logical_change_log(), Some(std::time::Duration::from_secs(1))).unwrap();
    e.logical_committed.lock().unwrap().insert(999, (CommitSeq(5), false));
    let xid_ok = 201u64;
    e.record_logical_change(s.id(), main.id, 5, xid_ok, None, Message { transactional: true, prefix: "ok".into(), content: b"y".to_vec() });
    e.record_logical_committed(xid_ok, CommitSeq(12));
    e.flush_logical_committed_checked().unwrap();
    assert!(!e.logical_committed.lock().unwrap().contains_key(&999));
    assert_eq!(e.logical_change_log().commits_since(main.id, 5, 0, crate::logical_changes::OriginFilter::Any).len(), 1);

    // LogicalReserveGuard unreserves on drop/unwind, and keeps completed entry when disarmed.
    let xid_g = 202u64;
    e.record_logical_change(s.id(), main.id, 5, xid_g, None, Message { transactional: true, prefix: "g".into(), content: b"z".to_vec() });
    {
        let mut g = LogicalReserveGuard::new(&e);
        g.reserve(xid_g, CommitSeq(13));
        assert!(e.logical_committed.lock().unwrap().contains_key(&xid_g));
    }
    assert!(!e.logical_committed.lock().unwrap().contains_key(&xid_g));
    let mut g2 = LogicalReserveGuard::new(&e);
    g2.reserve(xid_g, CommitSeq(14));
    e.record_logical_committed(xid_g, CommitSeq(14));
    g2.disarm();
    assert_eq!(e.logical_committed.lock().unwrap().get(&xid_g), Some(&(CommitSeq(14), true)));
}

#[test]
fn logical_append_multi_writer_same_and_consecutive_batches() {
    use crate::logical_changes::{commit_lsn_for_seq, LogicalChangeLog, LogicalChangeRecorder, OriginFilter::Any, WalLevel};
    use pgarbor_common::BranchId;

    let log = LogicalChangeLog::new();
    let b = BranchId([1u8; 16]);
    let make_rec = |xid: u64, seq: u64| {
        let mut r = LogicalChangeRecorder::new(WalLevel::Logical, b, 5, xid);
        r.record_message(true, "p".into(), vec![xid as u8]);
        r.finish_commit(CommitSeq(seq), 100).unwrap()
    };
    // 3 writers in batch 1 (same commit_seq 10) + 2 consecutive 2-writer batches (11, 12).
    for (xid, seq) in [(1, 10), (2, 10), (3, 10), (4, 11), (5, 11), (6, 12), (7, 12)] {
        log.append(make_rec(xid, seq)).unwrap();
    }
    let recs = log.commits_since(b, 5, 0, Any);
    assert_eq!(recs.len(), 7);
    for w in recs.windows(2) {
        assert!(w[1].commit_seq >= w[0].commit_seq);
        assert!(w[1].lsn >= w[0].end_lsn, "lsns must strictly advance: {:?}", recs.iter().map(|r| (r.commit_seq.0, r.lsn, r.end_lsn)).collect::<Vec<_>>());
    }
    // Strictly decreasing commit_seq is still rejected.
    let mut reg = make_rec(8, 11);
    reg.lsn = commit_lsn_for_seq(CommitSeq(99));
    assert!(log.append(reg).is_err());
}

#[test]
fn group_commit_three_logical_writers_and_only_pending_concurrent() {
    use crate::engine::Engine;
    use crate::logical_changes::{LogicalChangeKind::Message, OriginFilter::Any};
    use crate::options::{EngineOptions, SessionRequest};
    use crate::sequence::{state::SequenceParams, store};
    use crate::types::TxnOptions;
    use pgarbor_branches::BranchRef;
    use pgarbor_common::KvWrite;
    use pgarbor_storage::MemVfs;
    use std::path::Path;

    let opts = EngineOptions { vfs: Some(Arc::new(MemVfs::new())), ..EngineOptions::default() };
    let e = Engine::create(Path::new("/gc-logical-3w.pga"), &opts).unwrap();
    let main = e.branches().get(&BranchRef::name("main")).unwrap();
    let s0 = e.attach_session(&SessionRequest::embedded("main")).unwrap();
    let params = SequenceParams { name: "seq1".into(), increment: 1, min_value: 1, max_value: 1000, start: 1, cache: 5, cycle: false };
    let mut st = e.begin(&s0, &TxnOptions::default()).unwrap();
    store::create(&mut st, 16384, &params).unwrap();
    st.commit().unwrap();
    let mut sopts = crate::logical_slots::CreateSlotOptions::new("gc_slot", "pgoutput");
    (sopts.temporary, sopts.export_snapshot) = (true, false);
    e.logical_slots().create_slot_with_snapshot(&e, &s0, &sopts, e.logical_change_log(), Some(std::time::Duration::from_secs(1))).unwrap();

    // Fire 3 writing sessions + 1 only_pending session concurrently across 2 waves.
    for wave in 0..2u32 {
        let barrier = Arc::new(std::sync::Barrier::new(4));
        let mut handles = Vec::new();
        for tid in 0..4u32 {
            let (e, b, main_id, params) = (Arc::clone(&e), Arc::clone(&barrier), main.id, params.clone());
            handles.push(std::thread::spawn(move || {
                let s = e.attach_session(&SessionRequest::embedded("main")).unwrap();
                let mut txn = e.begin(&s, &TxnOptions::default()).unwrap();
                txn.begin_statement().unwrap();
                if tid == 3 {
                    let _ = store::nextval(&mut txn, 16384, &params).unwrap();
                } else {
                    txn.kv("INSERT").put(format!("k{wave}_{tid}").as_bytes(), b"v").unwrap();
                }
                let xid = txn.request_xid().0;
                e.record_logical_change(s.id(), main_id, 5, xid, None, Message { transactional: true, prefix: "gc".into(), content: vec![wave as u8, tid as u8] });
                b.wait();
                txn.commit().unwrap();
            }));
        }
        for h in handles { h.join().unwrap(); }
        e.flush_logical_committed_checked().unwrap();
    }
    assert_eq!(e.logical_change_log().commits_since(main.id, 5, 0, Any).len(), 8);
}

#[test]
fn engine_micro_wal_crash_matrix() {
    use crate::engine::Engine;
    use crate::options::{EngineOptions, SessionRequest};
    use crate::types::TxnOptions;
    use pgarbor_branches::BranchRef;
    use pgarbor_common::{KvRead, KvWrite};
    use pgarbor_storage::{CompactOptions, EncryptedVfs, EncryptionKey, MemVfs, SyncMode, Vfs};
    use std::path::Path;

    let snapshot_vfs = |src: &MemVfs, db: &Path, wal: &Path| -> MemVfs {
        let dst = MemVfs::new();
        dst.write_bytes(db, src.read_bytes(db).unwrap());
        if src.exists(wal).unwrap() { dst.write_bytes(wal, src.read_bytes(wal).unwrap()); }
        dst
    };
    let put = |e: &Arc<Engine>, s: &crate::session::SessionHandle, k: &[u8], v: &[u8]| {
        let mut txn = e.begin(s, &TxnOptions::default()).unwrap();
        txn.begin_statement().unwrap();
        txn.kv("INSERT").put(k, v).unwrap();
        txn.commit().unwrap();
    };
    let get = |e: &Arc<Engine>, k: &[u8]| -> Option<Vec<u8>> {
        let main = e.branches().get(&BranchRef::name("main")).unwrap();
        e.branch_head(&main.id, 5).unwrap().get(k).unwrap()
    };

    let db_path = Path::new("/wal_matrix.pga");
    let wal_path = pgarbor_storage::wal::wal_path_for(db_path);
    let mem = Arc::new(MemVfs::new());
    let opts = EngineOptions { vfs: Some(mem.clone()), sync: SyncMode::Full, micro_wal: true, ..Default::default() };
    let e = Engine::create(db_path, &opts).unwrap();
    let s = e.attach_session(&SessionRequest::embedded("main")).unwrap();
    put(&e, &s, b"k1", b"v1");
    put(&e, &s, b"k2", b"v2");
    assert!(mem.exists(&wal_path).unwrap());

    // Crash snapshot before close/flush_durable: .wal holds un-checkpointed commits.
    let crash_ro = Arc::new(snapshot_vfs(&mem, db_path, &wal_path));
    let ro_err = Engine::open(db_path, &EngineOptions { vfs: Some(crash_ro), read_only: true, ..Default::default() }).unwrap_err();
    assert_eq!(ro_err.sqlstate.code(), "55000");

    // Reopen with micro_wal=false replays .wal and unlinks it.
    let crash_off = Arc::new(snapshot_vfs(&mem, db_path, &wal_path));
    let e_off = Engine::open(db_path, &EngineOptions { vfs: Some(crash_off.clone()), micro_wal: false, ..Default::default() }).unwrap();
    assert_eq!(get(&e_off, b"k1"), Some(b"v1".to_vec()));
    assert_eq!(get(&e_off, b"k2"), Some(b"v2".to_vec()));
    assert!(!crash_off.exists(&wal_path).unwrap());
    e_off.close().unwrap();

    // Reopen with micro_wal=true and torn tail replays valid prefix cleanly.
    let crash_torn = Arc::new(snapshot_vfs(&mem, db_path, &wal_path));
    let mut raw_wal = crash_torn.read_bytes(&wal_path).unwrap();
    raw_wal.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF, 0x11, 0x22]);
    crash_torn.write_bytes(&wal_path, raw_wal);
    let e_torn = Engine::open(db_path, &EngineOptions { vfs: Some(crash_torn), micro_wal: true, ..Default::default() }).unwrap();
    assert_eq!(get(&e_torn, b"k1"), Some(b"v1".to_vec()));
    assert_eq!(get(&e_torn, b"k2"), Some(b"v2".to_vec()));
    assert!(e_torn.container().has_wal());
    e_torn.close().unwrap();

    // Mixed synchronous_commit=off/on + large commit CoW fallback.
    e.set_session_synchronous_commit(s.id(), crate::durability::SynchronousCommit::Off);
    put(&e, &s, b"k_off", b"v_off");
    e.set_session_synchronous_commit(s.id(), crate::durability::SynchronousCommit::On);
    put(&e, &s, b"k_on", b"v_on");
    let mut big = e.begin(&s, &TxnOptions::default()).unwrap();
    big.begin_statement().unwrap();
    big.kv("INSERT").put(b"k_big", &vec![b'Z'; 4096]).unwrap();
    big.commit().unwrap();
    put(&e, &s, b"k_after_big", b"v_after_big");

    // 2PC prepare + crash snapshot + reopen + COMMIT PREPARED.
    let mut tp = e.begin(&s, &TxnOptions::default()).unwrap();
    tp.begin_statement().unwrap();
    tp.kv("INSERT").put(b"k_2pc", b"v_2pc").unwrap();
    tp.prepare_two_phase("g_wal", 10, 4).unwrap();
    let crash_2pc = Arc::new(snapshot_vfs(&mem, db_path, &wal_path));
    let e_2pc = Engine::open(db_path, &EngineOptions { vfs: Some(crash_2pc), micro_wal: true, ..Default::default() }).unwrap();
    e_2pc.finish_prepared("g_wal", true).unwrap();
    let crash_2pc_post = Arc::new(snapshot_vfs(&mem, db_path, &wal_path));
    drop(crash_2pc_post);
    assert_eq!(get(&e_2pc, b"k_2pc"), Some(b"v_2pc".to_vec()));
    e_2pc.close().unwrap();

    // compact() recreates .wal with bumped page_generation; subsequent commit survives crash.
    e.compact(&CompactOptions::default()).unwrap();
    assert!(e.container().has_wal());
    let pg_after_compact = e.container().wal_page_generation();
    assert!(pg_after_compact >= 1);
    put(&e, &s, b"k_post_compact", b"v_post_compact");
    let crash_compact = Arc::new(snapshot_vfs(&mem, db_path, &wal_path));
    let e_post_compact = Engine::open(db_path, &EngineOptions { vfs: Some(crash_compact), micro_wal: true, ..Default::default() }).unwrap();
    assert_eq!(get(&e_post_compact, b"k_post_compact"), Some(b"v_post_compact".to_vec()));
    e_post_compact.close().unwrap();

    // 8-writer concurrent group_commit with micro_wal=true.
    let handles: Vec<_> = (0..8u32).map(|i| {
        let e = Arc::clone(&e);
        std::thread::spawn(move || {
            let s = e.attach_session(&SessionRequest::embedded("main")).unwrap();
            put(&e, &s, format!("w{i}").as_bytes(), format!("v{i}").as_bytes());
        })
    }).collect();
    for h in handles { h.join().unwrap(); }
    for i in 0..8u32 { assert_eq!(get(&e, format!("w{i}").as_bytes()), Some(format!("v{i}").into_bytes())); }

    // Clean close() unlinks .wal.
    e.close().unwrap();
    assert!(!mem.exists(&wal_path).unwrap());

    // Encrypted + micro_wal=true fails closed with 0A000.
    let enc_vfs = Arc::new(EncryptedVfs::new(MemVfs::new(), EncryptionKey::from_raw([0x44; 32])));
    let enc_err = Engine::create(Path::new("/enc.pga"), &EngineOptions { vfs: Some(enc_vfs), micro_wal: true, ..Default::default() }).unwrap_err();
    assert_eq!(enc_err.sqlstate.code(), "0A000");
}
