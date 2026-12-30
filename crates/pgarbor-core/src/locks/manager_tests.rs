use super::*;
use pgarbor_common::BranchId;

fn tag(n: u32) -> LockTag {
    LockTag::Relation { branch: BranchId([1; 16]), database: 5, relid: n }
}

fn key_tag(k: u64) -> LockTag {
    let mut key = 16384u32.to_be_bytes().to_vec();
    key.extend_from_slice(&k.to_be_bytes());
    LockTag::Key { branch: BranchId([1; 16]), database: 5, key }
}

fn txn_scope(t: u64, s: u32) -> LockScope {
    LockScope::Transaction { txn: TxnId(t), subxact: SubXactId(s) }
}

fn make_session(id: i32) -> Arc<SessionShared> {
    SessionShared::detached(SessionId(id), BranchId([1; 16]), "main", 5)
}

#[test]
fn grant_count_and_release_one() {
    let mgr = LockManager::new();
    let tg = tag(16384);
    let s = shard_of(&tg);
    let mut st = mgr.lock_shard(s);
    assert!(mgr.add_grant_in(s, &mut st, &tg, SessionId(1), LockScope::Session, LockMode::Share));
    assert!(!mgr.add_grant_in(s, &mut st, &tg, SessionId(1), LockScope::Session, LockMode::Share));
    assert!(mgr.release_one_in(s, &mut st, SessionId(1), LockScope::Session, &tg, LockMode::Share));
    assert!(st.held_by.contains_key(&SessionId(1)));
    assert!(mgr.release_one_in(s, &mut st, SessionId(1), LockScope::Session, &tg, LockMode::Share));
    assert!(!st.held_by.contains_key(&SessionId(1)));
    assert!(!mgr.release_one_in(s, &mut st, SessionId(1), LockScope::Session, &tg, LockMode::Share));
}

#[test]
fn release_matching_filters_by_scope() {
    let mgr = LockManager::new();
    let t1 = tag(16384);
    let t2 = tag(16385);
    for (tg, scope) in [(t1.clone(), LockScope::Session), (t2.clone(), txn_scope(7, 0))] {
        let s = shard_of(&tg);
        let mut st = mgr.lock_shard(s);
        mgr.add_grant_in(s, &mut st, &tg, SessionId(1), scope, LockMode::Share);
    }
    let n = mgr.release_session(SessionId(1)).unwrap();
    assert_eq!(n, 1);
    assert!(mgr.holds(SessionId(1), &t2, LockMode::Share).unwrap());
    assert!(!mgr.holds(SessionId(1), &t1, LockMode::Share).unwrap());
}

#[test]
fn grant_waiters_grants_and_wakes() {
    let mgr = LockManager::new();
    let tg = tag(16384);
    let s = shard_of(&tg);
    let slot = WaitSlot::new();
    let mut st = mgr.lock_shard(s);
    st.entries.entry(tg.clone()).or_default().waiters.push_back(Waiter {
        session: SessionId(2),
        scope: LockScope::Session,
        mode: LockMode::Exclusive,
        slot: Arc::clone(&slot),
        since: Instant::now(),
        since_unix_ms: 0,
    });
    let mut woken = Vec::new();
    mgr.grant_waiters_in(s, &mut st, &tg, &mut woken).unwrap();
    assert_eq!(*lock_slot(&slot), WaitStatus::Granted);
    assert_eq!(st.entries[&tg].granted.len(), 1);
    assert_eq!(woken.len(), 1);
}

#[test]
fn fast_path_weak_locks_transfer_on_strong_acquire_and_release_cleanly() {
    let mgr = Arc::new(LockManager::new());
    let rel = tag(16384);
    let bucket = strong_rel_bucket(&rel).unwrap();
    let s1 = make_session(1);
    let s2 = make_session(2);
    let limits = WaitLimits {
        deadlock_timeout_ms: 50,
        lock_timeout_ms: 0,
        statement_deadline: None,
    };

    assert_eq!(
        mgr.acquire(&s1, txn_scope(10, 0), &rel, LockMode::RowExclusive, WaitPolicy::Block, &limits)
            .unwrap(),
        AcquireResult::Acquired { newly: true }
    );
    // Stored on fast path: visible in `holds` and `snapshot`.
    assert!(mgr.holds(SessionId(1), &rel, LockMode::RowExclusive).unwrap());
    assert_eq!(mgr.snapshot().unwrap().len(), 1);
    assert_eq!(mgr.strong_rel_refs[bucket].0.load(Ordering::SeqCst), 0);

    // Strong NoWait transfers s1 to heavyweight shard and reports NotAvailable.
    assert_eq!(
        mgr.acquire(&s2, txn_scope(20, 0), &rel, LockMode::AccessExclusive, WaitPolicy::NoWait, &limits)
            .unwrap(),
        AcquireResult::NotAvailable
    );
    assert_eq!(mgr.strong_rel_refs[bucket].0.load(Ordering::SeqCst), 0);
    assert!(mgr.holds(SessionId(1), &rel, LockMode::RowExclusive).unwrap());
    assert_eq!(mgr.snapshot().unwrap().len(), 1);
    assert!(
        mgr.lock_shard(shard_of(&rel))
            .entries
            .get(&rel)
            .is_some_and(|e| e.granted.len() == 1)
    );

    mgr.release_txn(SessionId(1), TxnId(10)).unwrap();
    assert!(!mgr.holds(SessionId(1), &rel, LockMode::RowExclusive).unwrap());
    assert!(mgr.snapshot().unwrap().is_empty());

    // Now strong lock succeeds and releases its strong_rel_refs slot cleanly.
    assert_eq!(
        mgr.acquire(&s2, txn_scope(20, 0), &rel, LockMode::AccessExclusive, WaitPolicy::Block, &limits)
            .unwrap(),
        AcquireResult::Acquired { newly: true }
    );
    assert_eq!(mgr.strong_rel_refs[bucket].0.load(Ordering::SeqCst), 1);
    mgr.release_txn(SessionId(2), TxnId(20)).unwrap();
    assert_eq!(mgr.strong_rel_refs[bucket].0.load(Ordering::SeqCst), 0);
    assert!(mgr.snapshot().unwrap().is_empty());
}

#[test]
fn concurrent_fast_path_and_disjoint_key_locks_plus_deadlock() {
    let mgr = Arc::new(LockManager::new());
    let rel = tag(16384);
    let limits = WaitLimits {
        deadlock_timeout_ms: 50,
        lock_timeout_ms: 2000,
        statement_deadline: None,
    };
    let handles: Vec<_> = (1..=8i32)
        .map(|tid| {
            let mgr = Arc::clone(&mgr);
            let rel = rel.clone();
            std::thread::spawn(move || {
                let sess = make_session(tid);
                for i in 0..200u64 {
                    let txn = (tid as u64) * 1000 + i;
                    let scope = txn_scope(txn, 0);
                    let key = key_tag((tid as u64) * 1000 + i);
                    mgr.acquire(&sess, scope, &rel, LockMode::RowExclusive, WaitPolicy::Block, &limits)
                        .unwrap();
                    mgr.acquire(&sess, scope, &key, LockMode::ForNoKeyUpdate, WaitPolicy::Block, &limits)
                        .unwrap();
                    mgr.release_txn(sess.id, TxnId(txn)).unwrap();
                }
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    assert!(mgr.snapshot().unwrap().is_empty());
    assert_eq!(mgr.aux_active.load(Ordering::Acquire), 0);
    assert_eq!(mgr.advisory_active.load(Ordering::Acquire), 0);

    // Two-session cross-shard deadlock returns 40P01.
    let s1 = make_session(10);
    let s2 = make_session(20);
    let k1 = key_tag(1);
    let k2 = key_tag(2);
    mgr.acquire(&s1, txn_scope(100, 0), &k1, LockMode::ForUpdate, WaitPolicy::Block, &limits)
        .unwrap();
    mgr.acquire(&s2, txn_scope(200, 0), &k2, LockMode::ForUpdate, WaitPolicy::Block, &limits)
        .unwrap();
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let (m1, m2) = (Arc::clone(&mgr), Arc::clone(&mgr));
    let (b1, b2) = (Arc::clone(&barrier), Arc::clone(&barrier));
    let (ss1, ss2) = (Arc::clone(&s1), Arc::clone(&s2));
    let (kk1, kk2) = (k1.clone(), k2.clone());
    let t1 = std::thread::spawn(move || {
        b1.wait();
        m1.acquire(&ss1, txn_scope(100, 0), &kk2, LockMode::ForUpdate, WaitPolicy::Block, &limits)
    });
    let t2 = std::thread::spawn(move || {
        b2.wait();
        m2.acquire(&ss2, txn_scope(200, 0), &kk1, LockMode::ForUpdate, WaitPolicy::Block, &limits)
    });
    let r1 = t1.join().unwrap();
    let r2 = t2.join().unwrap();
    let deadlocked = [&r1, &r2]
        .into_iter()
        .filter(|r| matches!(r, Err(e) if e.sqlstate.code() == "40P01"))
        .count();
    assert_eq!(deadlocked, 1, "r1={r1:?}, r2={r2:?}");
    mgr.release_txn(s1.id, TxnId(100)).unwrap();
    mgr.release_txn(s2.id, TxnId(200)).unwrap();
    assert!(mgr.snapshot().unwrap().is_empty());
}

#[test]
fn has_other_key_locks_with_prefixes_checks_owner_scope_and_prefix() {
    let mgr = LockManager::default();
    let br = BranchId([1; 16]);
    let pfx = 16384u32.to_be_bytes();
    let other_pfx = 16385u32.to_be_bytes();
    let mut key = pfx.to_vec();
    key.extend_from_slice(&42u64.to_be_bytes());
    let tag = LockTag::Key { branch: br, database: 5, key };
    let s = shard_of(&tag);
    let mut st = mgr.lock_shard(s);
    mgr.add_grant_in(s, &mut st, &tag, SessionId(1), txn_scope(10, 0), LockMode::ForUpdate);
    drop(st);

    assert!(!mgr.has_other_key_locks_with_prefixes(SessionId(1), br, 5, &[&pfx]));
    assert!(mgr.has_other_key_locks_with_prefixes(SessionId(2), br, 5, &[&pfx]));
    assert!(!mgr.has_other_key_locks_with_prefixes(SessionId(2), br, 5, &[&other_pfx]));
    assert!(!mgr.has_other_key_locks_with_prefixes(SessionId(2), br, 6, &[&pfx]));
    assert!(!mgr.has_other_key_locks_with_prefixes(SessionId(2), BranchId([2; 16]), 5, &[&pfx]));
}

#[test]
fn wait_for_transaction_race_leaves_no_leaked_grant() {
    let mgr = Arc::new(LockManager::default());
    let br = BranchId([9; 16]);
    let holder = SessionShared::detached(SessionId(1), br, "main", 5);
    let waiter = SessionShared::detached(SessionId(2), br, "main", 5);
    let limits = WaitLimits {
        lock_timeout_ms: 2000,
        ..WaitLimits::default()
    };
    for i in 1..=200u64 {
        let txn = TxnId(i);
        *holder.running() = Some(crate::session::Running { txn, snapshot: None, cursors: Default::default() });
        let m = Arc::clone(&mgr);
        let h = Arc::clone(&holder);
        let t = std::thread::spawn(move || {
            std::thread::yield_now();
            *h.running() = None;
            m.release_txn(h.id, txn).unwrap();
        });
        mgr.wait_for_transaction(&waiter, txn_scope(1000 + i, 0), &holder, txn, &limits).unwrap();
        t.join().unwrap();
        assert!(mgr.snapshot().unwrap().is_empty(), "leaked lock on iteration {i}");
    }
}

#[test]
fn log_lock_failures_silent_by_default() {
    let mgr = LockManager::new();
    let rel = tag(16384);
    let s1 = make_session(1);
    let s2 = make_session(2);
    let logs = Arc::new(Mutex::new(Vec::<String>::new()));
    let sink = Arc::clone(&logs);
    s2.interrupts.set_lock_wait_logger(Some(Arc::new(move |msg| {
        sink.lock().unwrap().push(msg.to_owned());
    })));
    let limits = WaitLimits {
        deadlock_timeout_ms: 500,
        lock_timeout_ms: 20,
        statement_deadline: None,
    };
    assert_eq!(
        mgr.acquire(&s1, txn_scope(10, 0), &rel, LockMode::RowExclusive, WaitPolicy::Block, &limits)
            .unwrap(),
        AcquireResult::Acquired { newly: true }
    );
    assert_eq!(
        mgr.acquire(&s2, txn_scope(20, 0), &rel, LockMode::AccessExclusive, WaitPolicy::NoWait, &limits)
            .unwrap(),
        AcquireResult::NotAvailable
    );
    let err = mgr
        .acquire(&s2, txn_scope(20, 0), &rel, LockMode::AccessExclusive, WaitPolicy::Block, &limits)
        .unwrap_err();
    assert_eq!(err.sqlstate, pgarbor_common::SqlState::LOCK_NOT_AVAILABLE);
    assert!(logs.lock().unwrap().is_empty(), "expected no logs by default");
    mgr.release_txn(s1.id, TxnId(10)).unwrap();
}

#[test]
fn log_lock_failures_emits_on_nowait_and_lock_timeout() {
    let mgr = LockManager::new();
    let rel = tag(16384);
    let s1 = make_session(1);
    let s2 = make_session(2);
    let logs = Arc::new(Mutex::new(Vec::<String>::new()));
    let sink = Arc::clone(&logs);
    s2.interrupts.set_lock_wait_logger(Some(Arc::new(move |msg| {
        sink.lock().unwrap().push(msg.to_owned());
    })));
    s2.interrupts.set_log_lock_failures(true);
    let limits = WaitLimits {
        deadlock_timeout_ms: 500,
        lock_timeout_ms: 20,
        statement_deadline: None,
    };
    assert_eq!(
        mgr.acquire(&s1, txn_scope(10, 0), &rel, LockMode::Share, WaitPolicy::Block, &limits)
            .unwrap(),
        AcquireResult::Acquired { newly: true }
    );
    // Weak lock conflict hits Layer 2 (Join::Wait) on NOWAIT.
    assert_eq!(
        mgr.acquire(&s2, txn_scope(20, 0), &rel, LockMode::RowExclusive, WaitPolicy::NoWait, &limits)
            .unwrap(),
        AcquireResult::NotAvailable
    );
    // Strong lock conflict hits Layer 3 on NOWAIT.
    assert_eq!(
        mgr.acquire(&s2, txn_scope(20, 0), &rel, LockMode::AccessExclusive, WaitPolicy::NoWait, &limits)
            .unwrap(),
        AcquireResult::NotAvailable
    );
    // SKIP LOCKED must NOT log a lock failure.
    assert_eq!(
        mgr.acquire(&s2, txn_scope(20, 0), &rel, LockMode::AccessExclusive, WaitPolicy::SkipLocked, &limits)
            .unwrap(),
        AcquireResult::NotAvailable
    );
    // lock_timeout logs a lock failure.
    let err = mgr
        .acquire(&s2, txn_scope(20, 0), &rel, LockMode::AccessExclusive, WaitPolicy::Block, &limits)
        .unwrap_err();
    assert_eq!(err.sqlstate, pgarbor_common::SqlState::LOCK_NOT_AVAILABLE);

    let out = logs.lock().unwrap().clone();
    assert_eq!(
        out,
        vec![
            "LOG:  process 2 could not obtain RowExclusiveLock on relation 16384 of database 5",
            "LOG:  process 2 could not obtain AccessExclusiveLock on relation 16384 of database 5",
            "LOG:  process 2 could not obtain AccessExclusiveLock on relation 16384 of database 5",
        ]
    );
    mgr.release_txn(s1.id, TxnId(10)).unwrap();
}
