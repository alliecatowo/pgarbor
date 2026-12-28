//! What an index build needs from the engine while other sessions keep writing: waiting for their
//! transactions without locking them out, and writes that depend on what is committed by then.
use pgarbor_common::{KvRead, KvWrite};
use pgarbor_core::alloc::row_key;
use pgarbor_core::{BackendState, Engine, EngineOptions, IsolationLevel, LockMode, SessionHandle, SessionRequest, Txn, TxnKind, TxnOptions, WaitLimits, WaitPolicy};
use pgarbor_storage::MemVfs;
use std::path::Path;
use std::sync::mpsc;
use std::sync::Arc;
use std::time::Duration;

const T: u32 = 16400;

fn engine() -> Arc<Engine> {
    let options = EngineOptions { vfs: Some(Arc::new(MemVfs::new())), ..EngineOptions::default() };
    Engine::create(Path::new("index.pga"), &options).unwrap()
}

fn session(e: &Arc<Engine>) -> SessionHandle {
    e.attach_session(&SessionRequest::embedded("main")).unwrap()
}

fn begin(e: &Arc<Engine>, s: &SessionHandle, isolation: IsolationLevel) -> Txn {
    let mut t = e.begin(s, &TxnOptions { kind: TxnKind::Explicit, isolation, ..TxnOptions::default() }).unwrap();
    t.begin_statement().unwrap();
    t
}

/// Runs `wait` on a transaction of its own and tells when it is over.
fn waiting(e: &Arc<Engine>, wait: impl FnOnce(&mut Txn) -> pgarbor_common::Result<()> + Send + 'static) -> mpsc::Receiver<pgarbor_common::Result<()>> {
    let (done, over) = mpsc::channel();
    let e = Arc::clone(e);
    std::thread::spawn(move || {
        let s = session(&e);
        let mut t = begin(&e, &s, IsolationLevel::ReadCommitted);
        let _ = done.send(wait(&mut t));
    });
    over
}

fn still_waits(over: &mpsc::Receiver<pgarbor_common::Result<()>>) -> bool {
    matches!(over.recv_timeout(Duration::from_millis(200)), Err(mpsc::RecvTimeoutError::Timeout))
}

#[test]
fn lockers_are_waited_for_but_not_kept_out() {
    let e = engine();
    let (s, later) = (session(&e), session(&e));
    let mut writer = begin(&e, &s, IsolationLevel::ReadCommitted);
    writer.lock_relation(T, LockMode::RowExclusive, WaitPolicy::Block).unwrap();
    let over = waiting(&e, |t| t.wait_for_lockers(&[T], LockMode::Share));
    assert!(still_waits(&over));
    // Another writer gets its lock at once, and nobody waits for it.
    let mut second = begin(&e, &later, IsolationLevel::ReadCommitted);
    second.lock_relation(T, LockMode::RowExclusive, WaitPolicy::NoWait).unwrap();
    writer.commit().unwrap();
    over.recv_timeout(Duration::from_secs(10)).unwrap().unwrap();
    second.commit().unwrap();
}

#[test]
fn a_restarted_transaction_is_waited_for_until_its_commit_only() {
    let e = engine();
    let s = session(&e);
    let mut writer = begin(&e, &s, IsolationLevel::ReadCommitted);
    writer.lock_relation(T, LockMode::RowExclusive, WaitPolicy::Block).unwrap();
    let over = waiting(&e, |t| t.wait_for_lockers(&[T], LockMode::Share));
    assert!(still_waits(&over));
    writer.end_and_restart(true, &mut |_| Ok(None)).unwrap();
    over.recv_timeout(Duration::from_secs(10)).unwrap().unwrap();
    assert_eq!(s.shared().running_transaction(), Some(writer.id()));
}

#[test]
fn snapshots_are_waited_for_while_something_reads_under_them() {
    let e = engine();
    let (rr, rc) = (session(&e), session(&e));
    let wait = |t: &mut Txn| {
        let limit = t.snapshot().unwrap().commit_seq;
        t.wait_for_older_snapshots(limit)
    };
    // Between two statements READ COMMITTED has no snapshot.
    let mut idle = begin(&e, &rc, IsolationLevel::ReadCommitted);
    rc.shared().update_activity(|a| a.state = BackendState::IdleInTransaction);
    waiting(&e, wait).recv_timeout(Duration::from_secs(10)).unwrap().unwrap();
    // With a suspended query it has.
    let view = idle.kv("FETCH").open_pinned_view().unwrap();
    rc.shared().update_activity(|a| a.state = BackendState::Active);
    rc.shared().update_activity(|a| a.state = BackendState::IdleInTransaction);
    idle.begin_statement().unwrap();
    let over = waiting(&e, wait);
    assert!(still_waits(&over));
    drop(view);
    idle.commit().unwrap();
    over.recv_timeout(Duration::from_secs(10)).unwrap().unwrap();

    let reader = begin(&e, &rr, IsolationLevel::RepeatableRead);
    rr.shared().update_activity(|a| a.state = BackendState::IdleInTransaction);
    let over = waiting(&e, wait);
    assert!(still_waits(&over));
    reader.rollback().unwrap();
    over.recv_timeout(Duration::from_secs(10)).unwrap().unwrap();
}

#[test]
fn a_wait_for_a_transaction_that_waits_back_is_a_deadlock() {
    let e = engine();
    let s = session(&e);
    let mut writer = begin(&e, &s, IsolationLevel::ReadCommitted);
    writer.set_limits(WaitLimits { deadlock_timeout_ms: 600_000, ..WaitLimits::default() });
    writer.lock_relation(T, LockMode::RowExclusive, WaitPolicy::Block).unwrap();
    let over = waiting(&e, |t| {
        t.set_limits(WaitLimits { deadlock_timeout_ms: 300, ..WaitLimits::default() });
        t.lock_relation(T, LockMode::ShareUpdateExclusive, WaitPolicy::Block)?;
        t.wait_for_lockers(&[T], LockMode::Share)
    });
    std::thread::sleep(Duration::from_millis(50));
    writer.lock_relation(T, LockMode::ShareUpdateExclusive, WaitPolicy::Block).unwrap();
    let error = over.recv_timeout(Duration::from_secs(10)).unwrap().unwrap_err();
    assert_eq!(error.sqlstate, pgarbor_common::SqlState::DEADLOCK_DETECTED);
    assert!(error.into_inner().detail.unwrap_or_default().contains("waits for ShareLock on virtual transaction"));
}

#[test]
fn a_guarded_write_needs_the_rows_it_was_made_from() {
    let e = engine();
    let (s, other) = (session(&e), session(&e));
    let mut t = begin(&e, &s, IsolationLevel::ReadCommitted);
    for rowid in 1..=2 {
        t.kv("INSERT").put(&row_key(T, rowid), b"old").unwrap();
    }
    t.commit().unwrap();

    let mut t = begin(&e, &s, IsolationLevel::ReadCommitted);
    let before = t.snapshot().unwrap().clone();
    let index = |rowid: u8| [&(T + 1).to_be_bytes()[..], &[rowid]].concat();
    for rowid in 1..=2u8 {
        t.write_if_unchanged(&index(rowid), Some(b"entry"), &[&row_key(T, u64::from(rowid))]).unwrap();
    }
    let mut w = begin(&e, &other, IsolationLevel::ReadCommitted);
    w.kv("UPDATE").put(&row_key(T, 2), b"new").unwrap();
    w.commit().unwrap();
    t.commit().unwrap();

    let mut t = begin(&e, &s, IsolationLevel::ReadCommitted);
    assert_eq!(t.kv("SELECT").get(&index(1)).unwrap().as_deref(), Some(&b"entry"[..]));
    assert_eq!(t.kv("SELECT").get(&index(2)).unwrap(), None);
    let upper = (T + 1).to_be_bytes();
    assert_eq!(t.changed_keys(&before, &T.to_be_bytes(), Some(&upper)).unwrap(), vec![row_key(T, 2).to_vec()]);
}
