use super::*;
use crate::options::{EngineOptions, SessionRequest};
use pgarbor_storage::MemVfs;

#[test]
fn own_and_running_ids_bound_the_snapshot() {
    assert_eq!(XidSnapshot::new(Some(9), vec![], 10), XidSnapshot { xmin: 9, xmax: 9, running: vec![] });
    assert_eq!(XidSnapshot::new(Some(9), vec![5], 12), XidSnapshot { xmin: 5, xmax: 12, running: vec![5] });
}

#[test]
fn an_unassigned_transaction_bounds_nothing() {
    assert_eq!(XidSnapshot::new(None, vec![], 10), XidSnapshot { xmin: 10, xmax: 10, running: vec![] });
    assert_eq!(XidSnapshot::new(None, vec![5], 12), XidSnapshot { xmin: 5, xmax: 12, running: vec![5] });
}

#[test]
fn strength_order() {
    assert!(strength(LockMode::ForKeyShare) < strength(LockMode::ForShare));
    assert!(strength(LockMode::ForShare) < strength(LockMode::ForNoKeyUpdate));
    assert!(strength(LockMode::ForNoKeyUpdate) < strength(LockMode::ForUpdate));
    assert_eq!(strength(LockMode::AccessShare), 0);
}

#[test]
fn isolation_parse_roundtrip() {
    for l in [IsolationLevel::ReadCommitted, IsolationLevel::RepeatableRead, IsolationLevel::Serializable] {
        assert_eq!(IsolationLevel::parse(l.as_pg_str()).unwrap(), l);
    }
}

#[test]
fn a_commit_while_the_snapshot_is_taken_is_in_the_data_and_not_in_flight() {
    let opts = EngineOptions { vfs: Some(Arc::new(MemVfs::new())), ..EngineOptions::default() };
    let engine = Engine::create("xid-test.pga".as_ref(), &opts).unwrap();
    let writer_session = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
    let reader_session = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
    let mut writer = engine.begin(&writer_session, &TxnOptions::default()).unwrap();
    writer.overlay.put(b"a", b"1").unwrap();
    writer.request_xid();
    let xid = writer.id.0;
    let reader = engine.begin(&reader_session, &TxnOptions::default()).unwrap();

    let mut writer = Some(writer);
    let (data, xids) = reader
        .paired_snapshot(&mut || {
            if let Some(writer) = writer.take() {
                writer.commit().unwrap();
            }
        })
        .unwrap();

    assert!(writer.is_none());
    assert_eq!(data.commit_seq, engine.container().snapshot().commit_seq());
    assert!(xid < xids.xmax && !xids.running.contains(&xid), "{xids:?}");
}

/// A commit shows its head, then records its storage changes: a statement between the two saw neither
/// a truncate, and the next one has to.
#[test]
fn a_change_recorded_after_its_head_was_read_still_counts() {
    let opts = EngineOptions { vfs: Some(Arc::new(MemVfs::new())), ..EngineOptions::default() };
    let engine = Engine::create("late-test.pga".as_ref(), &opts).unwrap();
    let writer_session = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
    let reader_session = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
    let keeps = TxnOptions { isolation: IsolationLevel::RepeatableRead, ..TxnOptions::default() };
    let mut reader = engine.begin(&reader_session, &keeps).unwrap();
    reader.begin_statement().unwrap();
    let mut writer = engine.begin(&writer_session, &TxnOptions::default()).unwrap();
    writer.overlay.put(b"a", b"1").unwrap();
    writer.commit().unwrap();
    reader.begin_statement().unwrap();
    let seq = engine.container().snapshot().commit_seq();
    let change = (SubXactId::TOP, 16400, crate::later::StorageChange::Emptied);
    engine.storage_changes.publish(reader.branch, reader.database, seq, &[change], || None);
    reader.begin_statement().unwrap();
    let later = reader.snapshot.as_ref().and_then(|s| s.later.as_ref()).unwrap();
    assert_eq!(later.changed().len(), 1);
}

#[test]
fn txn_visit_range_merges_overlay_and_respects_early_stop() {
    let opts = EngineOptions { vfs: Some(Arc::new(MemVfs::new())), ..EngineOptions::default() };
    let engine = Engine::create("visit-range-test.pga".as_ref(), &opts).unwrap();
    let sess = engine.attach_session(&SessionRequest::embedded("main")).unwrap();

    let mut writer = engine.begin(&sess, &TxnOptions::default()).unwrap();
    writer.begin_statement().unwrap();
    for (k, v) in [(b"b", b"2"), (b"d", b"4"), (b"f", b"6")] {
        writer.overlay.put(k, v).unwrap();
    }
    writer.commit().unwrap();

    let mut txn = engine.begin(&sess, &TxnOptions::default()).unwrap();
    txn.begin_statement().unwrap();
    // Clean overlay fast path.
    let mut clean = Vec::new();
    txn.visit_range(Bound::Unbounded, Bound::Unbounded, &mut |k, v| {
        clean.push((k.to_vec(), v.to_vec()));
        Ok(true)
    })
    .unwrap();
    assert_eq!(
        clean,
        vec![(b"b".to_vec(), b"2".to_vec()), (b"d".to_vec(), b"4".to_vec()), (b"f".to_vec(), b"6".to_vec())]
    );

    // Interleaved overlay insert before/middle/after, update, delete, and tombstone of missing key.
    txn.overlay.put(b"a", b"1").unwrap();
    txn.overlay.put(b"c", b"3").unwrap();
    txn.overlay.put(b"d", b"40").unwrap();
    txn.overlay.delete(b"b").unwrap();
    txn.overlay.delete(b"e").unwrap();
    txn.overlay.put(b"g", b"7").unwrap();

    let mut merged = Vec::new();
    txn.visit_range(Bound::Unbounded, Bound::Unbounded, &mut |k, v| {
        merged.push((k.to_vec(), v.to_vec()));
        Ok(true)
    })
    .unwrap();
    assert_eq!(
        merged,
        vec![
            (b"a".to_vec(), b"1".to_vec()),
            (b"c".to_vec(), b"3".to_vec()),
            (b"d".to_vec(), b"40".to_vec()),
            (b"f".to_vec(), b"6".to_vec()),
            (b"g".to_vec(), b"7".to_vec()),
        ]
    );

    // Early stop stops immediately without yielding tail overlay keys.
    let mut early = Vec::new();
    txn.visit_range(Bound::Included(&b"a"[..]), Bound::Included(&b"g"[..]), &mut |k, v| {
        early.push((k.to_vec(), v.to_vec()));
        Ok(early.len() < 2)
    })
    .unwrap();
    assert_eq!(early, vec![(b"a".to_vec(), b"1".to_vec()), (b"c".to_vec(), b"3".to_vec())]);

    // ReadView opened before subsequent overlay write + savepoint rollback keeps exact old view.
    let view = txn.overlay.open_view();
    let mark = txn.overlay.mark();
    txn.overlay.put(b"d", b"999").unwrap();
    txn.overlay.put(b"z", b"26").unwrap();
    let mut in_view = Vec::new();
    txn.visit_range_in(Some(&view), Bound::Unbounded, Bound::Unbounded, usize::MAX, &mut |k, v| {
        in_view.push((k.to_vec(), v.to_vec()));
        Ok(true)
    })
    .unwrap();
    assert_eq!(in_view, merged);
    txn.overlay.rollback_to(mark).unwrap();
}
