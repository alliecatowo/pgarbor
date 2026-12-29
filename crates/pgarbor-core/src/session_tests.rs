use super::*;
use crate::options::SessionRequest;

fn branch() -> BranchId {
    BranchId([7u8; 16])
}

fn req() -> SessionRequest {
    SessionRequest::embedded("main")
}

#[test]
fn pids_unique_start_at_1000_and_wrap() {
    let reg = SessionRegistry::new();
    let a = reg.register(branch(), "main", &req(), 100, &[], 1).unwrap();
    let b = reg.register(branch(), "main", &req(), 100, &[], 1).unwrap();
    let c = reg.register(branch(), "main", &req(), 100, &[], 1).unwrap();
    assert_eq!(a.id, SessionId(FIRST_PID));
    assert_eq!(b.id, SessionId(FIRST_PID + 1));
    assert_eq!(c.id, SessionId(FIRST_PID + 2));
    // A freed pid is not reused immediately: allocation continues from next_pid.
    assert!(reg.unregister(a.id).unwrap());
    let d = reg.register(branch(), "main", &req(), 100, &[], 1).unwrap();
    assert_eq!(d.id, SessionId(FIRST_PID + 3));
    // Wrap: i32::MAX is handed out, then the next allocation returns to FIRST_PID.
    *reg.next_pid.lock().unwrap() = i32::MAX;
    let e = reg.register(branch(), "main", &req(), 100, &[], 1).unwrap();
    let f = reg.register(branch(), "main", &req(), 100, &[], 1).unwrap();
    assert_eq!(e.id, SessionId(i32::MAX));
    assert_eq!(f.id, SessionId(FIRST_PID));
    // Live ids are never duplicated.
    let ids: Vec<SessionId> = reg.all().iter().map(|s| s.id).collect();
    let mut dedup = ids.clone();
    dedup.sort();
    dedup.dedup();
    assert_eq!(ids.len(), dedup.len());
}

#[test]
fn pid_skips_in_use() {
    let reg = SessionRegistry::new();
    let _a = reg.register(branch(), "main", &req(), 100, &[], 1).unwrap();
    *reg.next_pid.lock().unwrap() = FIRST_PID;
    let b = reg.register(branch(), "main", &req(), 100, &[], 1).unwrap();
    assert_eq!(b.id, SessionId(FIRST_PID + 1));
}

#[test]
fn max_sessions_enforced_fatal_53300() {
    let reg = SessionRegistry::new();
    let _a = reg.register(branch(), "main", &req(), 2, &[], 1).unwrap();
    let _b = reg.register(branch(), "main", &req(), 2, &[], 1).unwrap();
    match reg.register(branch(), "main", &req(), 2, &[], 1) {
        Ok(_) => panic!("third session must be refused"),
        Err(e) => {
            assert!(e.sqlstate == SqlState::TOO_MANY_CONNECTIONS);
            assert_eq!(e.severity, Severity::Fatal);
            assert_eq!(e.message, "sorry, too many clients already");
        }
    }
    assert_eq!(reg.all().len(), 2);
}

#[test]
fn interrupt_parent_cycles_check_each_session_once() {
    let reg = SessionRegistry::new();
    let a = reg.register(branch(), "main", &req(), 10, &[], 1).unwrap();
    let b = reg.register(branch(), "main", &req(), 10, &[], 1).unwrap();
    a.interrupts.set_parent(&a);
    assert!(a.interrupts.check().is_ok());
    a.interrupts.set_parent(&b);
    b.interrupts.set_parent(&a);
    b.interrupts.request_cancel();
    assert_eq!(a.interrupts.check().unwrap_err().sqlstate, SqlState::QUERY_CANCELED);
    assert!(a.interrupts.check().is_ok());
}

#[test]
fn activity_initialized_idle() {
    let reg = SessionRegistry::new();
    let s = reg.register(branch(), "main", &req(), 10, &[], 42).unwrap();
    let act = s.activity();
    assert_eq!(act.state, BackendState::Idle);
    assert!(act.query.is_empty());
    assert_eq!(act.state_change_ms, 42);
    assert_eq!(s.backend_start_ms, 42);
    assert_eq!(s.cancel_key.len(), 4);
}

#[test]
fn cancel_requires_exact_key() {
    let reg = SessionRegistry::new();
    let s = reg.register(branch(), "main", &req(), 10, &[], 1).unwrap();
    let pid = s.id.0;
    let key = s.cancel_key.clone();
    let mut wrong = key.clone();
    wrong[0] ^= 0xff;
    // Wrong key: false, and nothing is set.
    assert!(!reg.cancel_with_key(pid, &wrong).unwrap());
    assert!(!reg.cancel_with_key(pid, &key[..key.len() - 1]).unwrap());
    assert!(!reg.cancel_with_key(pid + 1000, &key).unwrap());
    assert!(s.interrupts.check().is_ok());
    // Right key: cancel fires exactly once.
    assert!(reg.cancel_with_key(pid, &key).unwrap());
    match s.interrupts.check() {
        Ok(()) => panic!("cancel must fire"),
        Err(e) => assert!(e.sqlstate == SqlState::QUERY_CANCELED),
    }
    assert!(s.interrupts.check().is_ok());
}

#[test]
fn random_bytes_length_and_variation() {
    let a = random_bytes(32).unwrap();
    let b = random_bytes(32).unwrap();
    assert_eq!(a.len(), 32);
    assert_eq!(b.len(), 32);
    assert_ne!(a, b);
    assert!(random_bytes(0).unwrap().is_empty());
    assert_eq!(random_bytes(13).unwrap().len(), 13);
}

#[test]
fn constant_time_eq_behaves() {
    assert!(constant_time_eq(b"abcd", b"abcd"));
    assert!(!constant_time_eq(b"abcd", b"abce"));
    assert!(!constant_time_eq(b"abc", b"abcd"));
}

#[test]
fn zero_clone_activity_timestamps_match_activity() {
    let reg = SessionRegistry::new();
    let s = reg.register(branch(), "main", &req(), 10, &[], 10).unwrap();
    assert_eq!(s.xact_start_us(), None);
    assert_eq!(s.query_start_us(), None);
    assert_eq!(s.activity_timestamps(), (None, None));

    s.update_activity(|a| {
        a.query = "SELECT 1".repeat(1024);
        a.xact_start_us = Some(0);
        a.query_start_us = Some(u64::MAX);
    });
    assert_eq!(s.xact_start_us(), Some(0));
    assert_eq!(s.query_start_us(), Some(u64::MAX));
    assert_eq!(s.activity_timestamps(), (Some(0), Some(u64::MAX)));

    s.update_activity(|a| {
        a.xact_start_us = Some(1_700_000_000_000_000);
        a.query_start_us = Some(1_700_000_000_000_123);
    });
    assert_eq!(s.xact_start_us(), Some(1_700_000_000_000_000));
    assert_eq!(s.query_start_us(), Some(1_700_000_000_000_123));
    assert_eq!(
        s.activity_timestamps(),
        (Some(1_700_000_000_000_000), Some(1_700_000_000_000_123))
    );
}

#[test]
fn lock_free_activity_mirrors_match_activity() {
    let reg = SessionRegistry::new();
    let s = reg.register(branch(), "main", &req(), 10, &[], 10).unwrap();
    assert_eq!(s.current_txn(), None);
    assert_eq!(s.backend_xid(), None);
    assert_eq!(s.backend_state(), BackendState::Idle);
    assert_eq!(s.xid_state(), (None, None));
    assert_eq!(s.oldest_needed_xid(), None);

    s.update_activity(|a| {
        a.state = BackendState::Active;
        a.txn = Some(TxnId(42));
        a.backend_xid = Some(TxnId(77));
        a.xid_commit_seq = Some(CommitSeq(0));
    });
    assert_eq!(s.current_txn(), Some(TxnId(42)));
    assert_eq!(s.backend_xid(), Some(TxnId(77)));
    assert_eq!(s.backend_state(), BackendState::Active);
    assert_eq!(s.xid_state(), (Some(TxnId(77)), Some(CommitSeq(0))));
    assert_eq!(s.oldest_needed_xid(), Some(77));

    s.update_activity(|a| {
        a.state = BackendState::IdleInTransaction;
        a.xid_commit_seq = Some(CommitSeq(99));
    });
    assert_eq!(s.backend_state(), BackendState::IdleInTransaction);
    assert_eq!(s.xid_state(), (Some(TxnId(77)), Some(CommitSeq(99))));

    s.update_activity(|a| {
        a.state = BackendState::Idle;
        a.txn = None;
        a.backend_xid = None;
        a.xid_commit_seq = None;
    });
    assert_eq!(s.current_txn(), None);
    assert_eq!(s.backend_xid(), None);
    assert_eq!(s.backend_state(), BackendState::Idle);
    assert_eq!(s.xid_state(), (None, None));
    assert_eq!(s.oldest_needed_xid(), None);
}
