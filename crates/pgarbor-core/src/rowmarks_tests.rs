use super::*;

const KEY: StorageKey = StorageKey { branch: BranchId([1; 16]), database: 5, relid: 16400, storage: 0 };

fn mark(xmax: u64, cid: Option<u32>) -> Option<RowMark> {
    Some(RowMark { xmax, cid })
}

fn total_runs(marks: &RowMarks) -> usize {
    marks
        .shards
        .iter()
        .map(|s| s.inner.lock().unwrap_or_else(|e| e.into_inner()).runs)
        .sum()
}

fn group_counts(marks: &RowMarks) -> (usize, usize) {
    let mut g = 0;
    let mut ids = 0;
    for s in marks.shards.iter() {
        let inner = s.inner.lock().unwrap_or_else(|e| e.into_inner());
        g += inner.groups.len();
        ids += inner.group_ids.len();
    }
    (g, ids)
}

#[test]
fn a_bulk_delete_is_one_run_and_can_be_split() {
    let marks = RowMarks::default();
    for slot in [1, 2, 3, 5, 4] {
        assert_eq!(marks.end_version(KEY, slot, 0, 10, 0, LockMode::ForNoKeyUpdate), 0);
    }
    assert_eq!(total_runs(&marks), 1);
    marks.finish(&[10], 11, Vec::new());
    // Rolled back, yet visible until another transaction overwrites it.
    assert_eq!(marks.get(&KEY, 3), mark(10, Some(0)));
    marks.lock_version(KEY, 3, 0, 12, &|x| x == 12, LockMode::ForUpdate);
    assert_eq!(total_runs(&marks), 3);
    assert_eq!([2, 3, 4, 6].map(|s| marks.get(&KEY, s).map(|m| m.xmax)), [Some(10), Some(12), Some(10), None]);
}

#[test]
fn a_replacement_inherits_the_locks_still_held() {
    let marks = RowMarks::default();
    marks.lock_version(KEY, 1, 0, 10, &|x| x == 10, LockMode::ForUpdate);
    assert_eq!(marks.end_version(KEY, 1, 0, 10, 4, LockMode::ForNoKeyUpdate), 10);
    assert_eq!(marks.get(&KEY, 1), mark(10, Some(4)));
    // A finished locker leaves nothing to inherit.
    marks.lock_version(KEY, 2, 0, 10, &|x| x == 10, LockMode::ForUpdate);
    marks.finish(&[10], 11, Vec::new());
    assert_eq!(marks.end_version(KEY, 2, 0, 11, 0, LockMode::ForNoKeyUpdate), 0);
}

#[test]
fn moved_rows_are_known_while_somebody_may_look_for_them() {
    let marks = RowMarks::default();
    let run = |first, last| EndedRun { xid: 10, key: KEY, first, last };
    marks.rows_moved(12, vec![run(3, 5), run(9, 9)]);
    assert_eq!([2, 3, 5, 6, 9].map(|r| marks.moved_away(&KEY, r)), [false, true, true, false, true]);
    marks.prune(|| 11);
    assert!(marks.moved_away(&KEY, 4));
    marks.prune(|| 12);
    assert!(!marks.moved_away(&KEY, 4));
    assert!(marks.moved.lock().unwrap().moved.is_empty());
}

#[test]
fn shared_lockers_form_a_group() {
    let marks = RowMarks::default();
    marks.lock_version(KEY, 1, 0, 10, &|x| x == 10, LockMode::ForShare);
    marks.lock_version(KEY, 1, 0, 11, &|x| x == 11, LockMode::ForShare);
    let group = marks.get(&KEY, 1);
    assert_eq!(group, mark(1, None));
    // Asking again for a lock already held changes nothing.
    marks.lock_version(KEY, 1, 0, 11, &|x| x == 11, LockMode::ForKeyShare);
    assert_eq!(marks.get(&KEY, 1), group);
    marks.finish(&[10, 11], 12, Vec::new());
    marks.lock_version(KEY, 1, 0, 12, &|x| x == 12, LockMode::ForShare);
    assert_eq!(marks.get(&KEY, 1), mark(12, None));
}

#[test]
fn a_group_goes_once_no_row_names_it() {
    let marks = RowMarks::default();
    let lock = |slot, xid: u64| marks.lock_version(KEY, slot, 0, xid, &|x| x == xid, LockMode::ForShare);
    lock(1, 10);
    for xid in 11..100 {
        lock(1, xid);
        marks.finish(&[xid], xid + 1, Vec::new());
    }
    assert_eq!(group_counts(&marks), (1, 1));
    // Two rows name one group: it stays until both have moved on.
    lock(2, 10);
    lock(1, 100);
    lock(2, 100);
    assert_eq!(group_counts(&marks), (1, 1));
    lock(1, 101);
    assert_eq!(group_counts(&marks), (2, 2));
    marks.forget_storage(&KEY);
    assert_eq!(group_counts(&marks), (0, 0));
    assert_eq!(total_runs(&marks), 0);
}

#[test]
fn a_replaced_version_tells_whether_its_key_stayed() {
    let marks = RowMarks::default();
    let own = |x: u64| x == 10;
    assert_eq!(marks.replaced(&KEY, 1), None);
    marks.end_version(KEY, 1, 0, 10, 0, LockMode::ForNoKeyUpdate);
    assert_eq!(marks.replaced(&KEY, 1), Some(Replaced { key_kept: true, running: true }));
    // Another transaction's key share lock leaves the version replaced.
    marks.lock_version(KEY, 1, 0, 11, &|x| x == 11, LockMode::ForKeyShare);
    assert_eq!(marks.get(&KEY, 1).and_then(|m| m.cid), Some(0));
    marks.finish(&[10], 11, Vec::new());
    assert_eq!(marks.replaced(&KEY, 1), Some(Replaced { key_kept: true, running: false }));
    // The own stronger lock counts, as in PostgreSQL.
    marks.lock_version(KEY, 2, 0, 10, &own, LockMode::ForUpdate);
    assert_eq!(marks.replaced(&KEY, 2), None);
    marks.end_version(KEY, 2, 0, 10, 1, LockMode::ForNoKeyUpdate);
    assert_eq!(marks.replaced(&KEY, 2), Some(Replaced { key_kept: false, running: true }));
}

#[test]
fn committed_deletions_go_when_no_older_transaction_runs() {
    let marks = RowMarks::default();
    marks.end_version(KEY, 7, 0, 10, 0, LockMode::ForNoKeyUpdate);
    marks.finish(&[10], 12, vec![EndedRun { xid: 10, key: KEY, first: 7, last: 7 }]);
    marks.prune(|| 11);
    assert_eq!(marks.get(&KEY, 7), mark(10, Some(0)));
    marks.prune(|| 12);
    assert_eq!(marks.get(&KEY, 7), None);
    assert_eq!(total_runs(&marks), 0);
}

#[test]
fn cross_bucket_ended_run_and_concurrent_updates_clean_up() {
    use std::sync::Arc;
    let marks = Arc::new(RowMarks::default());
    marks.end_version(KEY, 1, 0, 5, 0, LockMode::ForNoKeyUpdate);
    marks.end_version(KEY, 25, 0, 5, 0, LockMode::ForNoKeyUpdate);
    marks.finish(&[5], 20, vec![EndedRun { xid: 5, key: KEY, first: 1, last: 25 }]);
    marks.prune(|| 20);
    assert_eq!(marks.get(&KEY, 1), None);
    assert_eq!(marks.get(&KEY, 25), None);
    assert_eq!(total_runs(&marks), 0);

    let handles: Vec<_> = (0..8u64)
        .map(|tid| {
            let marks = Arc::clone(&marks);
            std::thread::spawn(move || {
                for i in 0..200u64 {
                    let xid = 100 + tid * 1000 + i;
                    let slot = 1 + tid * 32 + (i % 16);
                    marks.end_version(KEY, slot, 0, xid, 0, LockMode::ForNoKeyUpdate);
                    assert!(marks.being_ended(&KEY, slot, &|x| x == 0));
                    marks.finish(&[xid], xid + 1, vec![EndedRun { xid, key: KEY, first: slot, last: slot }]);
                }
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    marks.prune(|| u64::MAX);
    assert_eq!(total_runs(&marks), 0);
    assert_eq!(marks.total_runs.load(Ordering::Relaxed), 0);
    assert_eq!(marks.dead_mask.load(Ordering::Acquire), 0);
}
