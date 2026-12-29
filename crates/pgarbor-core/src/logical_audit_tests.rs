//! Focused tests for Audit 1 #23.4: logical slot invalidation on destructive branch ops,
//! `LogicalChangeLog::truncate_before` pruning, and immediate writer-finish wakeups.

use std::sync::Arc;
use std::time::Duration;

use pgarbor_branches::{
    history::HistoryTarget, BranchRef, CreateOptions, CreateSource, DeleteOptions, PurgeFilter,
    ResetOptions, ResetTarget,
};
use pgarbor_common::{BranchId, CommitSeq, KvWrite, Oid};
use pgarbor_storage::{MemVfs, SyncMode};

use crate::logical_changes::{
    commit_lsn_for_seq, LogicalChangeKind, LogicalCommitRecord, OriginFilter,
};
use crate::logical_slots::{CreateSlotOptions, SlotInvalidationCause, SlotWalStatus};
use crate::{BranchAdminOptions, Engine, EngineOptions, SessionRequest, TxnOptions};

const DB: Oid = pgarbor_branches::POSTGRES_DATABASE_OID;

fn test_engine() -> Arc<Engine> {
    let opts = EngineOptions { vfs: Some(Arc::new(MemVfs::new())), sync: SyncMode::Off, ..Default::default() };
    Engine::create(std::path::Path::new("/audit/logical.pga"), &opts).unwrap()
}

fn create_slot(e: &Arc<Engine>, branch: &str, name: &str) -> (BranchId, u64) {
    let mut req = SessionRequest::embedded(branch);
    req.database_oid = DB;
    let s = e.attach_session(&req).unwrap();
    let rec = e.branches().get(&BranchRef::name(branch)).unwrap();
    let mut opts = CreateSlotOptions::new(name, "pgoutput");
    opts.export_snapshot = false;
    let res = e
        .logical_slots()
        .create_slot(e, &s, &opts, e.logical_change_log(), Some(Duration::from_secs(1)))
        .unwrap();
    (rec.id, res.consistent_point_lsn)
}

fn append_msg(e: &Engine, branch: BranchId, seq: u64) -> u64 {
    let lsn = commit_lsn_for_seq(CommitSeq(seq));
    let rec = LogicalCommitRecord {
        branch,
        database: DB,
        commit_seq: CommitSeq(seq),
        lsn,
        end_lsn: lsn + 4096,
        xid: seq,
        commit_time_us: 0,
        origin: None,
        changes: vec![],
        encoded_bytes: 64,
    };
    e.logical_change_log().append(rec).unwrap()
}

#[test]
fn delete_reset_reset_at_and_purge_invalidate_logical_slots() {
    let e = test_engine();

    // 1. delete_branch
    e.create_branch("del_b", &CreateSource::branch("main"), &CreateOptions::default()).unwrap();
    let (del_id, _) = create_slot(&e, "del_b", "slot_del");
    append_msg(&e, del_id, 100);
    e.delete_branch(&BranchRef::name("del_b"), &DeleteOptions::default(), &BranchAdminOptions::default())
        .unwrap();
    let s = e.logical_slots().get_slot("slot_del").unwrap();
    assert_eq!(s.invalidation, Some(SlotInvalidationCause::BranchDeleted));
    assert_eq!(s.wal_status, SlotWalStatus::Lost);
    assert_eq!(e.logical_change_log().commit_count(del_id, DB), 0);

    // 2. reset_branch
    e.create_branch("rst_b", &CreateSource::branch("main"), &CreateOptions::default()).unwrap();
    e.create_snapshot(&BranchRef::name("rst_b"), "snap0").unwrap();
    let (rst_id, _) = create_slot(&e, "rst_b", "slot_rst");
    append_msg(&e, rst_id, 101);
    e.reset_branch(
        &BranchRef::name("rst_b"),
        &ResetTarget::Snapshot("snap0".into()),
        &ResetOptions::default(),
        &BranchAdminOptions::default(),
    )
    .unwrap();
    let s = e.logical_slots().get_slot("slot_rst").unwrap();
    assert_eq!(s.invalidation, Some(SlotInvalidationCause::BranchReset));
    assert_eq!(e.logical_change_log().commit_count(rst_id, DB), 0);

    // 3. reset_branch_at
    e.create_branch("rsta_b", &CreateSource::branch("main"), &CreateOptions::default()).unwrap();
    let (rsta_id, _) = create_slot(&e, "rsta_b", "slot_rsta");
    let entry = e.record_history_entry(&rsta_id, 1_000_000).unwrap();
    append_msg(&e, rsta_id, 102);
    e.reset_branch_at(
        &BranchRef::name("rsta_b"),
        &HistoryTarget::CommitSeq(entry.commit_seq),
        &ResetOptions::default(),
        &BranchAdminOptions::default(),
        2_000_000,
    )
    .unwrap();
    let s = e.logical_slots().get_slot("slot_rsta").unwrap();
    assert_eq!(s.invalidation, Some(SlotInvalidationCause::BranchReset));
    assert_eq!(e.logical_change_log().commit_count(rsta_id, DB), 0);

    // 4. purge_deleted (simulate a slot left on a retained deleted branch)
    e.create_branch("prg_b", &CreateSource::branch("main"), &CreateOptions::default()).unwrap();
    let prg_rec = e.branches().get(&BranchRef::name("prg_b")).unwrap();
    let (prg_id, _) = create_slot(&e, "prg_b", "slot_prg");
    append_msg(&e, prg_id, 103);
    e.branches().delete(&BranchRef::Id(prg_rec.id), &DeleteOptions { retain: true, ..Default::default() }).unwrap();
    assert!(e.logical_slots().get_slot("slot_prg").unwrap().invalidation.is_none());
    let purged = e.purge_deleted(&PurgeFilter::Id(prg_id)).unwrap();
    assert_eq!(purged, vec![prg_id]);
    let s = e.logical_slots().get_slot("slot_prg").unwrap();
    assert_eq!(s.invalidation, Some(SlotInvalidationCause::BranchDeleted));
    assert_eq!(e.logical_change_log().commit_count(prg_id, DB), 0);
}

#[test]
fn flush_and_prune_truncate_logical_change_log_to_min_restart_lsn() {
    let e = test_engine();
    let (main_id, _start_lsn) = create_slot(&e, "main", "slot_keep");
    let s = e.attach_session(&SessionRequest::embedded("main")).unwrap();
    let commit_msg = |val: &[u8]| {
        let mut txn = e.begin(&s, &TxnOptions::default()).unwrap();
        txn.begin_statement().unwrap();
        txn.kv("INSERT").put(b"k", val).unwrap();
        let xid = txn.request_xid().0;
        e.record_logical_change(
            s.id(),
            main_id,
            DB,
            xid,
            None,
            LogicalChangeKind::Message { transactional: true, prefix: "p".into(), content: val.to_vec() },
        );
        txn.commit().unwrap();
        e.flush_logical_committed_checked().unwrap();
    };

    commit_msg(b"m1");
    commit_msg(b"m2");
    let all = e.logical_change_log().commits_since(main_id, DB, 0, OriginFilter::Any);
    assert_eq!(all.len(), 2);
    let (end1, end2) = (all[0].end_lsn, all[1].end_lsn);

    // Advancing confirmed_flush/restart past commit 1 lets prune drop commit 1 only.
    e.logical_slots().advance_confirmed_flush("slot_keep", end1, Some(end1)).unwrap();
    assert_eq!(e.prune_logical_change_log(), 1);
    let remaining = e.logical_change_log().commits_since(main_id, DB, 0, OriginFilter::Any);
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].end_lsn, end2);

    // Triggering flush_logical_committed_checked also prunes commits <= min_restart_lsn.
    e.logical_slots().advance_confirmed_flush("slot_keep", end2, Some(end2)).unwrap();
    commit_msg(b"m3");
    let remaining = e.logical_change_log().commits_since(main_id, DB, 0, OriginFilter::Any);
    assert_eq!(remaining.len(), 1);
    assert!(remaining[0].end_lsn > end2);

    // Dropping the last slot lets prune reclaim the entire scope.
    e.logical_slots().drop_slot("slot_keep", None).unwrap();
    assert_eq!(e.prune_logical_change_log(), 1);
    assert_eq!(e.logical_change_log().commit_count(main_id, DB), 0);
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn writer_finish_wakes_inflight_waiter_immediately_on_commit_and_rollback() {
    let e = test_engine();
    let main_id = e.branches().get(&BranchRef::name("main")).unwrap().id;
    let writer_s = e.attach_session(&SessionRequest::embedded("main")).unwrap();
    let waiter_s = e.attach_session(&SessionRequest::embedded("main")).unwrap();

    for do_commit in [false, true] {
        let mut txn = e.begin(&writer_s, &TxnOptions::default()).unwrap();
        txn.begin_statement().unwrap();
        txn.kv("INSERT").put(b"k", b"v").unwrap();
        txn.request_xid();

        let e_w = Arc::clone(&e);
        let ws = Arc::clone(waiter_s.shared());
        let waiter = std::thread::spawn(move || {
            let start = std::time::Instant::now();
            e_w.logical_slots()
                .wait_for_inflight_writers(&e_w, main_id, DB, ws.id, &ws.interrupts, Some(Duration::from_secs(2)))
                .unwrap();
            start.elapsed()
        });

        // Give the waiter a moment to enter `wait_for_inflight_writers`.
        std::thread::sleep(Duration::from_millis(1));
        if do_commit {
            txn.commit().unwrap();
        } else {
            txn.rollback().unwrap();
        }
        let elapsed = waiter.join().unwrap();
        assert!(elapsed < Duration::from_secs(1), "waiter took too long: {elapsed:?}");
    }
}
