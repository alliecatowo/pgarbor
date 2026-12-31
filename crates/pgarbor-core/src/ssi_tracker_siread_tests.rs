use super::*;
use pgarbor_common::BranchId;

const SC: Scope = (BranchId([1; 16]), 5);

fn row_key(relid: u32, rowid: u64) -> Vec<u8> {
    let mut key = relid.to_be_bytes().to_vec();
    key.extend_from_slice(&rowid.to_be_bytes());
    key
}

#[test]
fn holders_carry_the_backend_and_go_with_the_transaction() {
    let t = SsiTracker::new();
    let point = row_key(16384, 7);
    {
        let mut g = t.lock();
        g.register(TxnId(1), SC, 0, false, SessionId(42));
        g.register(TxnId(2), SC, 0, false, SessionId(43));
        g.read(TxnId(1), KeyRange { lo: Bound::Included(point.clone()), hi: Bound::Included(point) }, 0).unwrap();
        let scan = KeyRange { lo: Bound::Included(16384u32.to_be_bytes().to_vec()), hi: Bound::Excluded(16385u32.to_be_bytes().to_vec()) };
        g.read(TxnId(2), scan, 0).unwrap();
    }
    let holders = t.siread_holders();
    assert_eq!(holders.len(), 2);
    assert_eq!((holders[0].txn, holders[0].session, holders[0].scope), (TxnId(1), SessionId(42), SC));
    assert_eq!((holders[1].txn, holders[1].session), (TxnId(2), SessionId(43)));
    assert_eq!(holders[1].reads.len(), 1);
    // A rolled back transaction releases its SIREAD ranges at once.
    t.lock().finish(TxnId(1), false, 0);
    let left = t.siread_holders();
    assert_eq!(left.iter().map(|h| h.txn).collect::<Vec<_>>(), vec![TxnId(2)]);
}

#[test]
fn read_replaced_ignores_commits_in_other_scopes() {
    let mut inner = Inner::default();
    let sc_a: Scope = (BranchId([1; 16]), 5);
    let sc_b: Scope = (BranchId([2; 16]), 5);
    let key = row_key(16384, 1);

    // Reader T1 in branch A reads `key` at snapshot 1.
    inner.register(TxnId(1), sc_a, 1, false, SessionId(1));
    inner.read(TxnId(1), KeyRange { lo: Bound::Included(key.clone()), hi: Bound::Included(key.clone()) }, 1).unwrap();

    // Writer T2 in branch B writes the exact same raw key bytes and commits at seq 2.
    inner.register(TxnId(2), sc_b, 1, false, SessionId(2));
    inner.write(TxnId(2), &key).unwrap();
    inner.finish(TxnId(2), true, 2);

    // Writer T3 in branch A writes `key` — branch B's commit MUST NOT suppress the conflict!
    inner.register(TxnId(3), sc_a, 1, false, SessionId(3));
    inner.write(TxnId(3), &key).unwrap();
    assert!(inner.xacts[&TxnId(1)].outs.contains(&TxnId(3)));
    assert!(inner.xacts[&TxnId(3)].ins.contains(&TxnId(1)));
}

#[test]
fn max_pred_locks_per_relation_controls_hull_collapse() {
    let tracker = SsiTracker::new();
    assert_eq!(tracker.pred_lock_limits(), (-2, 2));
    assert_eq!(tracker.hull_collapse_limit(), MAX_READ_RANGES);

    // Positive setting lowers the hull-collapse threshold.
    tracker.set_pred_lock_limits(3, 4);
    assert_eq!(tracker.pred_lock_limits(), (3, 4));
    assert_eq!(tracker.hull_collapse_limit(), 3);

    let limit = tracker.hull_collapse_limit();
    let mut inner = tracker.lock();
    inner.register(TxnId(1), SC, 0, false, SessionId(1));
    for n in 0..4u64 {
        let k = row_key(16384, n * 10);
        inner
            .read_with_limit(TxnId(1), KeyRange { lo: Bound::Included(k.clone()), hi: Bound::Included(k) }, 0, limit)
            .unwrap();
    }
    assert_eq!(inner.xacts[&TxnId(1)].reads.len(), 1);
    assert!(inner.xacts[&TxnId(1)].reads[0].contains(&row_key(16384, 15)));
    drop(inner);

    // Non-positive values preserve MAX_READ_RANGES (default -2 or 0).
    tracker.set_pred_lock_limits(0, 2);
    assert_eq!(tracker.hull_collapse_limit(), MAX_READ_RANGES);
    tracker.set_pred_lock_limits(-2, 2);
    assert_eq!(tracker.hull_collapse_limit(), MAX_READ_RANGES);
    tracker.set_pred_lock_limits(10_000, 2);
    assert_eq!(tracker.hull_collapse_limit(), MAX_READ_RANGES);
}

#[test]
fn max_pred_locks_per_transaction_scales_negative_per_rel_limit() {
    let tracker = SsiTracker::new();
    assert_eq!(tracker.max_pred_locks_per_transaction(), 64);
    assert_eq!(tracker.hull_collapse_limit(), MAX_READ_RANGES);

    tracker.set_max_pred_locks_per_transaction(1);
    assert_eq!(tracker.max_pred_locks_per_transaction(), 10);
    // per_rel == -2, per_xact == 10 => 10 / 2 == 5
    assert_eq!(tracker.hull_collapse_limit(), 5);

    tracker.set_max_pred_locks_per_transaction(128);
    assert_eq!(tracker.max_pred_locks_per_transaction(), 128);
    assert_eq!(tracker.hull_collapse_limit(), 64);

    // per_rel == -100 clamps to 1
    tracker.set_pred_lock_limits(-100, 2);
    assert_eq!(tracker.hull_collapse_limit(), 1);

    // per_rel == i64::MIN does not overflow
    tracker.set_pred_lock_limits(i64::MIN, 2);
    assert_eq!(tracker.hull_collapse_limit(), MAX_READ_RANGES);

    // per_rel == 0 ignores per_xact; positive per_rel takes precedence
    tracker.set_pred_lock_limits(0, 2);
    assert_eq!(tracker.hull_collapse_limit(), MAX_READ_RANGES);
    tracker.set_pred_lock_limits(7, 2);
    assert_eq!(tracker.hull_collapse_limit(), 7);
}

#[test]
fn serializable_buffers_clamps_and_reports_bytes() {
    let tracker = SsiTracker::new();
    assert_eq!(tracker.serializable_buffers(), 32);
    assert_eq!(tracker.serializable_buffer_bytes(), 32 * 8192);
    tracker.set_serializable_buffers(4);
    assert_eq!(tracker.serializable_buffers(), 16);
    assert_eq!(tracker.serializable_buffer_bytes(), 16 * 8192);
    tracker.set_serializable_buffers(64);
    assert_eq!(tracker.serializable_buffers(), 64);
    assert_eq!(tracker.serializable_buffer_bytes(), 64 * 8192);
    tracker.set_serializable_buffers(500_000);
    assert_eq!(tracker.serializable_buffers(), 131_072);
}
