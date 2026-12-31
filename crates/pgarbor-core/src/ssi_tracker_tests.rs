use super::super::MESSAGE;
use super::*;
use pgarbor_common::{BranchId, PgError, SqlState};
use std::sync::Arc;

const SC: Scope = (BranchId([1; 16]), 5);

fn t(n: u64) -> TxnId {
    TxnId(n)
}

fn reg(i: &mut Inner, id: u64, snap: u64, ro: bool) {
    i.register(t(id), SC, snap, ro, SessionId(1));
}

fn rd(i: &mut Inner, id: u64, lo: &[u8], hi: &[u8]) -> Result<()> {
    i.read(t(id), KeyRange { lo: Bound::Included(lo.to_vec()), hi: Bound::Included(hi.to_vec()) }, 0)
}

fn is_ssi(e: &PgError) -> bool {
    e.sqlstate == SqlState::SERIALIZATION_FAILURE
        && e.message == MESSAGE
        && e.hint.as_deref() == Some("The transaction might succeed if retried.")
        && e.detail.as_deref().is_some_and(|d| d.starts_with("Reason code: Canceled on "))
}

#[test]
fn idle_reader_does_not_retain_completed_readers() {
    let mut i = Inner::default();
    reg(&mut i, 1, 1, true);
    rd(&mut i, 1, b"x", b"x").unwrap();
    for id in 2..100 {
        reg(&mut i, id, 1, true);
        rd(&mut i, id, b"x", b"x").unwrap();
        i.pre_commit(t(id), 1).unwrap();
        i.finish(t(id), true, 1);
        assert_eq!(i.xacts.len(), 1);
        assert!(i.finished.is_empty());
    }
    // A capable writer can conflict with a completed reader, so retain it until the writer finishes.
    reg(&mut i, 100, 1, false);
    reg(&mut i, 101, 1, true);
    rd(&mut i, 101, b"x", b"x").unwrap();
    i.pre_commit(t(101), 1).unwrap();
    i.finish(t(101), true, 1);
    assert!(i.xacts.contains_key(&t(101)));
    i.write(t(100), b"x").unwrap();
    assert!(i.xacts[&t(101)].outs.contains(&t(100)));
    i.finish(t(100), false, 1);
    assert_eq!(i.xacts.len(), 1);
}

#[test]
fn write_skew_two_doctors_aborts_one() {
    let mut i = Inner::default();
    reg(&mut i, 1, 1, false);
    reg(&mut i, 2, 1, false);
    rd(&mut i, 1, b"doc1", b"doc2").unwrap();
    rd(&mut i, 2, b"doc1", b"doc2").unwrap();
    i.write(t(1), b"doc1").unwrap();
    i.write(t(2), b"doc2").unwrap();
    i.pre_commit(t(1), 1).unwrap();
    i.finish(t(1), true, 2);
    let e = i.pre_commit(t(2), 2).unwrap_err();
    assert!(is_ssi(&e), "{e:?}");
    assert_eq!(
        e.detail.as_deref(),
        Some("Reason code: Canceled on identification as a pivot, during commit attempt.")
    );
    i.finish(t(2), false, 2);
    assert!(i.xacts.is_empty());
}

#[test]
fn write_skew_second_committer_fails_at_write() {
    let mut i = Inner::default();
    reg(&mut i, 1, 1, false);
    reg(&mut i, 2, 1, false);
    rd(&mut i, 1, b"doc1", b"doc2").unwrap();
    rd(&mut i, 2, b"doc1", b"doc2").unwrap();
    i.write(t(1), b"doc1").unwrap();
    i.pre_commit(t(1), 1).unwrap();
    i.finish(t(1), true, 2);
    let e = i.write(t(2), b"doc2").unwrap_err();
    assert!(is_ssi(&e), "{e:?}");
}

#[test]
fn pivot_aborted_at_own_commit_when_not_yet_doomed() {
    // T1 -> T2 -> T3, T3 commits first; T2 (pivot) must fail.
    let mut i = Inner::default();
    reg(&mut i, 1, 1, false);
    reg(&mut i, 2, 1, false);
    reg(&mut i, 3, 1, false);
    rd(&mut i, 2, b"x", b"x").unwrap(); // T2 -> T3 (T3 writes x)
    i.write(t(3), b"x").unwrap();
    rd(&mut i, 1, b"y", b"y").unwrap(); // T1 -> T2 (T2 writes y)
    i.write(t(2), b"y").unwrap();
    i.pre_commit(t(3), 1).unwrap();
    i.finish(t(3), true, 2);
    let e = i.pre_commit(t(2), 2).unwrap_err();
    assert!(is_ssi(&e));
}

#[test]
fn disjoint_ranges_never_conflict() {
    let mut i = Inner::default();
    reg(&mut i, 1, 1, false);
    reg(&mut i, 2, 1, false);
    rd(&mut i, 1, b"a1", b"a9").unwrap();
    rd(&mut i, 2, b"b1", b"b9").unwrap();
    i.write(t(1), b"a5").unwrap();
    i.write(t(2), b"b5").unwrap();
    i.pre_commit(t(1), 1).unwrap();
    i.finish(t(1), true, 2);
    i.pre_commit(t(2), 2).unwrap();
    i.finish(t(2), true, 3);
    assert!(i.xacts.is_empty());
}

#[test]
fn adjacent_exclusive_bounds_do_not_touch() {
    let mut i = Inner::default();
    reg(&mut i, 1, 1, false);
    reg(&mut i, 2, 1, false);
    i.read(t(1), KeyRange { lo: Bound::Included(b"a".to_vec()), hi: Bound::Excluded(b"m".to_vec()) }, 0).unwrap();
    i.write(t(2), b"m").unwrap();
    assert!(i.xacts[&t(1)].outs.is_empty());
    i.write(t(2), b"l").unwrap();
    assert!(i.xacts[&t(1)].outs.contains(&t(2)));
}

#[test]
fn empty_and_inverted_ranges_are_ignored() {
    let mut i = Inner::default();
    reg(&mut i, 1, 1, false);
    reg(&mut i, 2, 1, false);
    i.write(t(2), b"k").unwrap();
    rd(&mut i, 1, b"z", b"a").unwrap();
    i.read(t(1), KeyRange { lo: Bound::Excluded(b"k".to_vec()), hi: Bound::Excluded(b"k".to_vec()) }, 0).unwrap();
    assert!(i.xacts[&t(1)].outs.is_empty());
}

#[test]
fn visible_committed_writer_is_not_concurrent() {
    let mut i = Inner::default();
    reg(&mut i, 1, 1, false);
    i.write(t(1), b"k").unwrap();
    reg(&mut i, 3, 2, false); // older snapshot: concurrent
    i.pre_commit(t(1), 2).unwrap();
    i.finish(t(1), true, 3);
    reg(&mut i, 2, 3, false); // snapshot includes seq 3
    rd(&mut i, 2, b"k", b"k").unwrap();
    assert!(i.xacts[&t(2)].outs.is_empty());
    rd(&mut i, 3, b"k", b"k").unwrap();
    assert!(i.xacts[&t(3)].outs.contains(&t(1)));
}

/// PG docs / README-SSI read-only anomaly: T2 (receipt) reads batch, T3 (close batch) commits,
/// T1 (report, READ ONLY) snapshots after T3 and reads receipts T2 is about to add.
#[test]
fn read_only_anomaly_aborts_pivot() {
    let mut i = Inner::default();
    reg(&mut i, 2, 5, false);
    rd(&mut i, 2, b"batch", b"batch").unwrap();
    reg(&mut i, 3, 5, false);
    i.write(t(3), b"batch").unwrap(); // T2 -> T3
    i.pre_commit(t(3), 5).unwrap();
    i.finish(t(3), true, 6);
    i.write(t(2), b"receipt").unwrap();
    reg(&mut i, 1, 6, true); // report snapshot sees T3
    rd(&mut i, 1, b"batch", b"batch").unwrap();
    rd(&mut i, 1, b"receipt", b"receipt").unwrap(); // T1 -> T2: dangerous
    let e = i.pre_commit(t(2), 6).unwrap_err();
    assert!(is_ssi(&e));
    i.finish(t(2), false, 6);
    i.pre_commit(t(1), 6).unwrap();
    i.finish(t(1), true, 6);
}

#[test]
fn read_only_before_t3_commit_is_safe() {
    let mut i = Inner::default();
    reg(&mut i, 2, 5, false);
    rd(&mut i, 2, b"batch", b"batch").unwrap();
    reg(&mut i, 1, 5, true); // report snapshots BEFORE T3 commits
    reg(&mut i, 3, 5, false);
    i.write(t(3), b"batch").unwrap();
    i.pre_commit(t(3), 5).unwrap();
    i.finish(t(3), true, 6);
    i.write(t(2), b"receipt").unwrap();
    rd(&mut i, 1, b"receipt", b"receipt").unwrap();
    i.pre_commit(t(2), 6).unwrap();
    i.finish(t(2), true, 7);
    i.pre_commit(t(1), 7).unwrap();
    i.finish(t(1), true, 7);
}

#[test]
fn rolled_back_transactions_leave_no_edges() {
    let mut i = Inner::default();
    reg(&mut i, 1, 1, false);
    reg(&mut i, 2, 1, false);
    rd(&mut i, 1, b"a", b"z").unwrap();
    i.write(t(2), b"k").unwrap();
    assert!(i.xacts[&t(1)].outs.contains(&t(2)));
    i.finish(t(2), false, 1);
    assert!(i.xacts[&t(1)].outs.is_empty());
    i.finish(t(1), true, 1);
    assert!(i.xacts.is_empty());
}

#[test]
fn committed_state_is_garbage_collected() {
    let mut i = Inner::default();
    reg(&mut i, 1, 1, false);
    reg(&mut i, 2, 1, false);
    i.write(t(1), b"k").unwrap();
    i.pre_commit(t(1), 1).unwrap();
    i.finish(t(1), true, 2);
    assert!(i.xacts.contains_key(&t(1))); // T2 may still not see it
    i.finish(t(2), false, 2);
    assert!(i.xacts.is_empty());
}

#[test]
fn read_ranges_collapse_but_still_conflict() {
    let mut i = Inner::default();
    reg(&mut i, 1, 1, false);
    for n in 0..(MAX_READ_RANGES as u32 + 5) {
        let k = n.to_be_bytes();
        i.read(t(1), KeyRange { lo: Bound::Included(k.to_vec()), hi: Bound::Included(k.to_vec()) }, 0).unwrap();
    }
    assert!(i.xacts[&t(1)].reads.len() <= MAX_READ_RANGES);
    reg(&mut i, 2, 1, false);
    i.write(t(2), &3u32.to_be_bytes()).unwrap();
    assert!(i.xacts[&t(1)].outs.contains(&t(2)));
}

#[test]
fn range_cover_ordering() {
    let a = KeyRange { lo: Bound::Unbounded, hi: Bound::Unbounded };
    let b = KeyRange { lo: Bound::Included(b"a".to_vec()), hi: Bound::Excluded(b"b".to_vec()) };
    assert!(a.covers(&b));
    assert!(!b.covers(&a));
    let c = KeyRange { lo: Bound::Excluded(b"a".to_vec()), hi: Bound::Included(b"b".to_vec()) };
    assert!(!b.covers(&c) && !c.covers(&b));
}

#[test]
fn index_items_are_handed_out_to_concurrent_transactions_only() {
    let mut i = Inner::default();
    reg(&mut i, 1, 5, false);
    reg(&mut i, 2, 5, false);
    let item = |n: i32| Arc::new(n) as IndexItem;
    let seen = |items: IndexItems| {
        items.into_iter().map(|(t, v)| (t.0, v.iter().map(|x| *x.downcast_ref::<i32>().unwrap()).collect::<Vec<_>>())).collect::<Vec<_>>()
    };
    assert!(seen(i.search(t(1), 7, item(10), 0).unwrap()).is_empty());
    assert_eq!(seen(i.index_key(t(2), 7, item(20)).unwrap()), [(1, vec![10])]);
    assert!(seen(i.index_key(t(2), 8, item(21)).unwrap()).is_empty());
    assert_eq!(seen(i.search(t(1), 7, item(11), 0).unwrap()), [(2, vec![20])]);
    // Another database's index with that OID.
    i.register(t(3), (BranchId([1; 16]), 6), 5, false, SessionId(1));
    assert!(seen(i.search(t(3), 7, item(12), 0).unwrap()).is_empty());
    // 1 -> 2 and 2 -> 1: whoever is second to commit fails. An edge to one that rolled back is none.
    i.add_edge(t(1), t(2), t(1), Phase::Read).unwrap();
    i.add_edge(t(2), t(9), t(2), Phase::Read).unwrap();
    i.add_edge(t(2), t(1), t(2), Phase::Read).unwrap();
    i.pre_commit(t(1), 5).unwrap();
    i.finish(t(1), true, 6);
    assert!(is_ssi(&i.pre_commit(t(2), 6).unwrap_err()));
    // A transaction that begins after the commit sees what 1 stored, and searches nothing 1 did.
    reg(&mut i, 4, 6, false);
    assert_eq!(seen(i.search(t(4), 7, item(13), 0).unwrap()), [(2, vec![20])]);
}

#[test]
fn many_reads_collapse_within_their_relation() {
    let mut i = Inner::default();
    reg(&mut i, 1, 5, false);
    let key = |relation: u32, n: u32| [relation.to_be_bytes(), n.to_be_bytes()].concat();
    rd(&mut i, 1, &key(20, 7), &key(20, 7)).unwrap();
    for n in 0..=MAX_READ_RANGES as u32 {
        rd(&mut i, 1, &key(30, n * 2), &key(30, n * 2)).unwrap();
    }
    let hit = |i: &Inner, k: Vec<u8>| i.xacts[&t(1)].reads.iter().any(|r| r.contains(&k));
    assert!(i.xacts[&t(1)].reads.len() < 5);
    assert!(hit(&i, key(20, 7)) && hit(&i, key(30, 1)) && hit(&i, key(30, 4)));
    assert!(!hit(&i, key(20, 8)) && !hit(&i, key(25, 0)));
}
