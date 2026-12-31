use super::*;
use pgarbor_common::KvWrite;
use std::sync::Arc;
use crate::options::{EngineOptions, SessionRequest};
use crate::session::SessionHandle;
use crate::types::{CommitOutcome, TxnOptions};
use pgarbor_branches::{CreateOptions, CreateSource};
use pgarbor_storage::{MemVfs, Vfs};
use std::path::Path;

const REL: RelId = 20000;

fn opts(vfs: &Arc<MemVfs>) -> EngineOptions {
    EngineOptions { vfs: Some(vfs.clone() as Arc<dyn Vfs>), ..Default::default() }
}

fn params() -> SequenceParams {
    SequenceParams { name: "s".into(), increment: 1, min_value: 1, max_value: i64::MAX, start: 1, cache: 1, cycle: false }
}

fn setup() -> (Arc<MemVfs>, Arc<Engine>) {
    let vfs = Arc::new(MemVfs::new());
    let engine = Engine::create(Path::new("seq.pga"), &opts(&vfs)).unwrap();
    let session = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
    let mut t = engine.begin(&session, &TxnOptions::default()).unwrap();
    t.begin_statement().unwrap();
    create(&mut t, REL, &params()).unwrap();
    assert!(matches!(t.commit().unwrap(), CommitOutcome::Committed { .. }));
    (vfs, engine)
}

fn next(engine: &Arc<Engine>, session: &SessionHandle) -> i64 {
    let mut t = engine.begin(session, &TxnOptions::default()).unwrap();
    t.begin_statement().unwrap();
    let v = nextval(&mut t, REL, &params()).unwrap();
    t.commit().unwrap();
    v
}

#[test]
fn sequence_merge_rechecks_after_a_concurrent_advance() {
    let (_vfs, engine) = setup();
    let apply = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
    let other = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
    let mut txn = engine.begin(&apply, &TxnOptions::default()).unwrap();
    txn.begin_statement().unwrap();
    let plan = SequenceMerge { relid: REL, params: params(), before: (1, false), after: (2, true) };
    for value in 1..=3 {
        assert_eq!(next(&engine, &other), value);
    }
    let (outcome, merged) = txn.commit_with_sequence_merges(&[plan]).unwrap();
    assert!(matches!(outcome, CommitOutcome::Committed { .. }));
    assert_eq!(merged, 0);
    assert_eq!(next(&engine, &other), 4);
}

#[test]
fn sequence_merge_and_row_overlay_share_the_commit() {
    let (_vfs, engine) = setup();
    let session = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
    let mut txn = engine.begin(&session, &TxnOptions::default()).unwrap();
    txn.begin_statement().unwrap();
    let key = 20001u32.to_be_bytes();
    txn.kv("INSERT").put(&key, b"row").unwrap();
    let plan = SequenceMerge { relid: REL, params: params(), before: (1, false), after: (2, true) };
    assert_eq!(txn.commit_with_sequence_merges(&[plan]).unwrap().1, 1);
    let mut read = engine.begin(&session, &TxnOptions::default()).unwrap();
    read.begin_statement().unwrap();
    assert_eq!(read.kv("SELECT").get(&key).unwrap(), Some(b"row".to_vec()));
    assert_eq!(read_state(&read, REL).unwrap().last_value, 2);
}

#[test]
fn interleaved_sessions_get_distinct_increasing_values() {
    let (_vfs, engine) = setup();
    let a = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
    let b = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
    assert_eq!(next(&engine, &a), 1);
    assert_eq!(next(&engine, &b), 2);
    assert_eq!(next(&engine, &a), 3);
    let mut t = engine.begin(&a, &TxnOptions::default()).unwrap();
    t.begin_statement().unwrap();
    assert_eq!(read_state(&t, REL).unwrap(), SequenceState { last_value: 3, log_cnt: 30, is_called: true });
    assert_eq!(currval(&t, REL, "s").unwrap(), 3);
    assert_eq!(lastval(&t).unwrap().1, 3);
}

#[test]
fn currval_before_nextval_and_read_only() {
    let (_vfs, engine) = setup();
    let s = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
    let mut t = engine.begin(&s, &TxnOptions::default()).unwrap();
    t.begin_statement().unwrap();
    assert_eq!(currval(&t, REL, "s").unwrap_err().message, "currval of sequence \"s\" is not yet defined in this session");
    assert_eq!(lastval(&t).unwrap_err().message, "lastval is not yet defined in this session");
    t.rollback().unwrap();
    let mut ro = engine.begin(&s, &TxnOptions { read_only: true, ..Default::default() }).unwrap();
    ro.begin_statement().unwrap();
    let e = nextval(&mut ro, REL, &params()).unwrap_err();
    assert_eq!(e.message, "cannot execute nextval() in a read-only transaction");
}

#[test]
fn setval_then_currval() {
    let (_vfs, engine) = setup();
    let s = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
    let mut t = engine.begin(&s, &TxnOptions::default()).unwrap();
    t.begin_statement().unwrap();
    assert_eq!(setval(&mut t, REL, &params(), 100, true).unwrap(), 100);
    assert_eq!(currval(&t, REL, "s").unwrap(), 100);
    assert_eq!(read_state(&t, REL).unwrap(), SequenceState { last_value: 100, log_cnt: 0, is_called: true });
    t.commit().unwrap();
    assert_eq!(next(&engine, &s), 101);
}

#[test]
fn sequence_created_in_rolled_back_txn_disappears() {
    let (_vfs, engine) = setup();
    let s = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
    let mut t = engine.begin(&s, &TxnOptions::default()).unwrap();
    t.begin_statement().unwrap();
    create(&mut t, 20001, &params()).unwrap();
    assert_eq!(nextval(&mut t, 20001, &params()).unwrap(), 1);
    assert_eq!(nextval(&mut t, 20001, &params()).unwrap(), 2);
    t.rollback().unwrap();
    let mut t2 = engine.begin(&s, &TxnOptions::default()).unwrap();
    t2.begin_statement().unwrap();
    assert!(read_state(&t2, 20001).is_err());
}

#[test]
fn crash_reopen_skips_and_clean_close_continues() {
    let (vfs, engine) = setup();
    let s = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
    for want in 1..=3 {
        assert_eq!(next(&engine, &s), want);
    }
    std::mem::drop(s);
    std::mem::drop(engine);
    let engine = Engine::open(Path::new("seq.pga"), &opts(&vfs)).unwrap();
    let s = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
    assert_eq!(next(&engine, &s), 34);
    std::mem::drop(s);
    std::mem::drop(engine);

    let (vfs, engine) = setup();
    let s = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
    for want in 1..=3 {
        assert_eq!(next(&engine, &s), want);
    }
    std::mem::drop(s);
    engine.close().unwrap();
    std::mem::drop(engine);
    let engine = Engine::open(Path::new("seq.pga"), &opts(&vfs)).unwrap();
    let s = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
    let mut t = engine.begin(&s, &TxnOptions::default()).unwrap();
    t.begin_statement().unwrap();
    assert_eq!(read_state(&t, REL).unwrap().log_cnt, 30);
    t.rollback().unwrap();
    assert_eq!(next(&engine, &s), 4);
}

#[test]
fn forked_branch_continues_from_parent_visible_value() {
    let (_vfs, engine) = setup();
    let s = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
    for want in 1..=3 {
        assert_eq!(next(&engine, &s), want);
    }
    engine.create_branch("child", &CreateSource::branch("main"), &CreateOptions::default()).unwrap();
    let c = engine.attach_session(&SessionRequest::embedded("child")).unwrap();
    assert_eq!(next(&engine, &c), 4);
    assert_eq!(next(&engine, &s), 4);
}

#[test]
fn bulk_nextval_in_one_txn_uses_single_commit_and_exact_log_cnt() {
    let (vfs, engine) = setup();
    let s = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
    let before = engine.container().commit_seq().0;
    let mut t = engine.begin(&s, &TxnOptions::default()).unwrap();
    t.begin_statement().unwrap();
    for want in 1..=50_000 {
        assert_eq!(nextval(&mut t, REL, &params()).unwrap(), want);
    }
    assert_eq!(engine.container().commit_seq().0, before, "no mini-commits during nextval");
    assert_eq!(read_state(&t, REL).unwrap(), SequenceState { last_value: 50_000, log_cnt: 28, is_called: true });
    let row_key = 20001u32.to_be_bytes();
    t.kv("INSERT").put(&row_key, b"ok").unwrap();
    assert!(matches!(t.commit().unwrap(), CommitOutcome::Committed { seq: Some(_) }));
    assert_eq!(engine.container().commit_seq().0, before + 1, "one commit bundles rows and ceiling");

    // Crash reopen skips past the flushed ceiling (50000 + 28 = 50028).
    std::mem::drop(s);
    std::mem::drop(engine);
    let engine = Engine::open(Path::new("seq.pga"), &opts(&vfs)).unwrap();
    let s = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
    assert_eq!(next(&engine, &s), 50_029);
}

#[test]
fn autocommit_inserts_piggyback_pending_ceiling_with_zero_extra_commits() {
    let (_vfs, engine) = setup();
    let s = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
    let before = engine.container().commit_seq().0;
    for i in 1u32..=100 {
        let mut t = engine.begin(&s, &TxnOptions::default()).unwrap();
        t.begin_statement().unwrap();
        let v = nextval(&mut t, REL, &params()).unwrap();
        assert_eq!(v, i as i64);
        let mut key = 20001u32.to_be_bytes().to_vec();
        key.extend_from_slice(&i.to_be_bytes());
        t.kv("INSERT").put(&key, b"r").unwrap();
        assert!(matches!(t.commit().unwrap(), CommitOutcome::Committed { seq: Some(_) }));
    }
    assert_eq!(engine.container().commit_seq().0, before + 100, "zero extra commits across 100 inserts");
}

#[test]
fn concurrent_standalone_nextval_flushes_inherited_pending_ceiling() {
    let (vfs, engine) = setup();
    let a = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
    let b = engine.attach_session(&SessionRequest::embedded("main")).unwrap();

    let mut ta = engine.begin(&a, &TxnOptions::default()).unwrap();
    ta.begin_statement().unwrap();
    assert_eq!(nextval(&mut ta, REL, &params()).unwrap(), 1);

    // Session B advances while A's pending ceiling is still unflushed, then commits first.
    assert_eq!(next(&engine, &b), 2);
    let after_b = engine.container().commit_seq().0;
    // A's ceiling was already persisted by B, so A's commit takes the zero-write shortcut.
    assert!(matches!(ta.commit().unwrap(), CommitOutcome::Committed { seq: None }));
    assert_eq!(engine.container().commit_seq().0, after_b);

    std::mem::drop(a);
    std::mem::drop(b);
    std::mem::drop(engine);
    let engine = Engine::open(Path::new("seq.pga"), &opts(&vfs)).unwrap();
    let s = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
    assert_eq!(next(&engine, &s), 34);
}

#[test]
fn setval_restart_drop_and_cycle_interplay() {
    // setval piggybacks another sequence's pending ceiling.
    let (vfs, engine) = setup();
    let rel2: RelId = 20002;
    let s = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
    let mut t = engine.begin(&s, &TxnOptions::default()).unwrap();
    t.begin_statement().unwrap();
    create(&mut t, rel2, &params()).unwrap();
    t.commit().unwrap();

    let mut t = engine.begin(&s, &TxnOptions::default()).unwrap();
    t.begin_statement().unwrap();
    assert_eq!(nextval(&mut t, REL, &params()).unwrap(), 1);
    assert_eq!(setval(&mut t, rel2, &params(), 50, true).unwrap(), 50);
    t.rollback().unwrap();
    std::mem::drop(s);
    std::mem::drop(engine);
    let engine = Engine::open(Path::new("seq.pga"), &opts(&vfs)).unwrap();
    let s = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
    assert_eq!(next(&engine, &s), 34);
    let mut r2 = engine.begin(&s, &TxnOptions::default()).unwrap();
    r2.begin_statement().unwrap();
    assert_eq!(nextval(&mut r2, rel2, &params()).unwrap(), 51);
    r2.commit().unwrap();
    std::mem::drop(s);
    std::mem::drop(engine);

    // ALTER SEQUENCE RESTART and DROP SEQUENCE in the same txn win over pending_persist.
    let (_vfs, engine) = setup();
    let s = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
    let mut t = engine.begin(&s, &TxnOptions::default()).unwrap();
    t.begin_statement().unwrap();
    create(&mut t, rel2, &params()).unwrap();
    t.commit().unwrap();

    let mut t = engine.begin(&s, &TxnOptions::default()).unwrap();
    t.begin_statement().unwrap();
    assert_eq!(nextval(&mut t, REL, &params()).unwrap(), 1);
    restart(&mut t, REL, 500).unwrap();
    assert_eq!(nextval(&mut t, rel2, &params()).unwrap(), 1);
    drop(&mut t, rel2).unwrap();
    t.commit().unwrap();
    assert_eq!(next(&engine, &s), 500);
    let mut check = engine.begin(&s, &TxnOptions::default()).unwrap();
    check.begin_statement().unwrap();
    assert!(read_state(&check, rel2).is_err());

    // Cycling and descending sequences persist their latest pending ceiling cleanly.
    let desc = SequenceParams {
        name: "d".into(),
        increment: -1,
        min_value: -100,
        max_value: -1,
        start: -1,
        cache: 1,
        cycle: false,
    };
    let cyc = SequenceParams {
        name: "c".into(),
        increment: 1,
        min_value: 1,
        max_value: 5,
        start: 1,
        cache: 1,
        cycle: true,
    };
    let (vfs, engine) = setup();
    let s = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
    let mut t = engine.begin(&s, &TxnOptions::default()).unwrap();
    t.begin_statement().unwrap();
    create(&mut t, 20003, &desc).unwrap();
    create(&mut t, 20004, &cyc).unwrap();
    t.commit().unwrap();

    let mut t = engine.begin(&s, &TxnOptions::default()).unwrap();
    t.begin_statement().unwrap();
    assert_eq!(nextval(&mut t, 20003, &desc).unwrap(), -1);
    for _ in 0..35 {
        let _ = nextval(&mut t, 20004, &cyc).unwrap();
    }
    let expected_cyc_next = nextval(&mut t, 20004, &cyc).unwrap();
    assert!((1..=5).contains(&expected_cyc_next));
    let cyc_visible = read_state(&t, 20004).unwrap();
    assert!(t.commit().unwrap() == CommitOutcome::Committed { seq: Some(engine.container().commit_seq()) });
    std::mem::drop(s);
    std::mem::drop(engine);
    let engine = Engine::open(Path::new("seq.pga"), &opts(&vfs)).unwrap();
    let s = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
    assert_eq!(next(&engine, &s), 1); // original REL untouched
    let mut r = engine.begin(&s, &TxnOptions::default()).unwrap();
    r.begin_statement().unwrap();
    assert_eq!(nextval(&mut r, 20003, &desc).unwrap(), -34);
    let after_cyc = read_state(&r, 20004).unwrap();
    assert_eq!(after_cyc.log_cnt, 0);
    assert!(after_cyc.is_called);
    assert_ne!(cyc_visible.last_value, 0);
}

#[test]
fn prepare_transaction_flushes_pending_sequence_ceiling() {
    let (vfs, engine) = setup();
    let s = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
    let mut t = engine.begin(&s, &TxnOptions::default()).unwrap();
    t.begin_statement().unwrap();
    assert_eq!(nextval(&mut t, REL, &params()).unwrap(), 1);
    t.kv("INSERT").put(&20001u32.to_be_bytes(), b"prepared").unwrap();
    t.prepare_two_phase("gid-seq-1", 10, 4).unwrap();

    std::mem::drop(s);
    std::mem::drop(engine);
    let engine = Engine::open(Path::new("seq.pga"), &opts(&vfs)).unwrap();
    let s = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
    assert_eq!(next(&engine, &s), 34, "crash before COMMIT PREPARED never reissues 1");
}

#[test]
fn has_any_pending_tracks_deferred_sequence_ceilings() {
    let (_vfs, engine) = setup();
    assert!(!engine.sequences().has_any_pending());
    let s = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
    let mut t = engine.begin(&s, &TxnOptions::default()).unwrap();
    t.begin_statement().unwrap();
    assert_eq!(nextval(&mut t, REL, &params()).unwrap(), 1);
    assert!(engine.sequences().has_any_pending());
    // setval flushes pending ceilings and clears the flag.
    assert_eq!(setval(&mut t, REL, &params(), 10, true).unwrap(), 10);
    assert!(!engine.sequences().has_any_pending());
    // A fresh nextval sets the flag again; invalidate_keys clears it when the sole pending entry drops.
    assert_eq!(nextval(&mut t, REL, &params()).unwrap(), 11);
    assert!(engine.sequences().has_any_pending());
    engine.sequences().invalidate_keys(&t.branch, t.database, &[REL]);
    assert!(!engine.sequences().has_any_pending());
    // flush_all clears it as well (after invalidate_keys reloaded from durable head value 10).
    assert_eq!(nextval(&mut t, REL, &params()).unwrap(), 11);
    assert!(engine.sequences().has_any_pending());
    t.rollback().unwrap();
    engine.sequences().flush_all(&engine).unwrap();
    assert!(!engine.sequences().has_any_pending());
}
