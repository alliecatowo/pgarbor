//! Transaction ids, command ids, slots and deleter marks of row versions (amendment
//! `pgarbor-common-row-versions`).
use pgarbor_common::{KvWrite, RowHeader};
use pgarbor_core::alloc::row_key;
use pgarbor_core::{Engine, EngineOptions, LockMode, SessionHandle, SessionRequest, Txn, TxnKind, TxnOptions};
use pgarbor_storage::MemVfs;
use std::path::Path;
use std::sync::Arc;

const T: u32 = 16400;
const FILE: &str = "versions.pga";

fn options(vfs: &Arc<MemVfs>) -> EngineOptions {
    EngineOptions { vfs: Some(vfs.clone()), ..EngineOptions::default() }
}

fn new_engine() -> (Arc<MemVfs>, Arc<Engine>) {
    let vfs = Arc::new(MemVfs::new());
    let e = Engine::create(Path::new(FILE), &options(&vfs)).unwrap();
    (vfs, e)
}

fn session(e: &Arc<Engine>) -> SessionHandle {
    e.attach_session(&SessionRequest::embedded("main")).unwrap()
}

fn begin(e: &Arc<Engine>, s: &SessionHandle) -> Txn {
    let mut t = e.begin(s, &TxnOptions { kind: TxnKind::Explicit, ..TxnOptions::default() }).unwrap();
    t.begin_statement().unwrap();
    t
}

fn insert(t: &mut Txn) -> (u64, RowHeader) {
    let cid = t.next_command().unwrap();
    let (rowid, slot, moved) = t.alloc_rows(T, &[32], 0).unwrap().rows[0];
    let header = RowHeader { moved, ..RowHeader::new(t.write_xid(), cid, slot) };
    store(t, rowid, &header);
    (rowid, header)
}

fn store(t: &mut Txn, rowid: u64, header: &RowHeader) {
    let mut value = Vec::new();
    header.encode(rowid, &mut value);
    value.extend_from_slice(&[1, 0]);
    t.kv("INSERT").put(&row_key(T, rowid), &value).unwrap();
}

fn update(t: &mut Txn, rowid: u64, old: &RowHeader) -> RowHeader {
    let cid = t.next_command().unwrap();
    let xmax = t.end_version(T, old, cid, LockMode::ForNoKeyUpdate);
    let new = RowHeader { xmax, ..RowHeader::new(t.write_xid(), cid, t.alloc_slots(T, 1).unwrap().start) };
    store(t, rowid, &new);
    new
}

#[test]
fn ids_and_slots_continue_after_a_restart() {
    let (vfs, e) = new_engine();
    let s = session(&e);
    let mut t = begin(&e, &s);
    let (rowid, first) = insert(&mut t);
    assert_eq!((rowid, first.slot), (1, 1));
    let second = update(&mut t, rowid, &first);
    assert_eq!((second.slot, second.cid, second.xmax), (2, 1, 0));
    let xid = t.xid().unwrap().0;
    t.commit().unwrap();
    drop(s);
    e.close().unwrap();
    drop(e);

    let e = Engine::open(Path::new(FILE), &options(&vfs)).unwrap();
    let s = session(&e);
    let mut t = begin(&e, &s);
    assert!(t.request_xid().0 > xid, "{} was used before the restart", t.request_xid().0);
    // Row 1 sits at slot 2, which only the stored counter tells.
    let (rowid, header) = insert(&mut t);
    // A row placed after all others takes its slot as row id.
    assert_eq!((rowid, header.slot), (3, 3));
}

#[test]
fn a_subtransaction_has_its_own_id_and_consumes_commands() {
    let (_vfs, e) = new_engine();
    let s = session(&e);
    let mut t = begin(&e, &s);
    let (_, outer) = insert(&mut t);
    t.savepoint("s").unwrap();
    let (_, inner) = insert(&mut t);
    assert_eq!(outer.xmin, t.xid().unwrap().0);
    assert!(inner.xmin > outer.xmin);
    t.rollback_to_savepoint("s").unwrap();
    let (_, again) = insert(&mut t);
    assert!(again.xmin > inner.xmin);
    t.release_savepoint("s").unwrap();
    let (_, last) = insert(&mut t);
    assert_eq!(last.xmin, outer.xmin);
    assert_eq!([outer.cid, inner.cid, again.cid, last.cid], [0, 1, 2, 3]);
}

#[test]
fn others_see_who_deletes_a_row_and_who_tried() {
    let (_vfs, e) = new_engine();
    let (a, b) = (session(&e), session(&e));
    let mut t = begin(&e, &a);
    let rows = [insert(&mut t).1, insert(&mut t).1];
    t.commit().unwrap();

    let mut t = begin(&e, &a);
    let reader = begin(&e, &b);
    let xid = t.request_xid().0;
    for v in &rows {
        assert_eq!(reader.version_state(T, v), (0, v.cid));
        let cid = t.next_command().unwrap();
        t.end_version(T, v, cid, LockMode::ForNoKeyUpdate);
        assert_eq!(reader.version_state(T, v), (xid, cid));
    }
    t.rollback().unwrap();
    assert_eq!(reader.version_state(T, &rows[1]), (xid, 1));

    // Committed: visible for the transaction that can still read the version, then gone.
    let mut t = begin(&e, &a);
    let xid = t.request_xid().0;
    let cid = t.next_command().unwrap();
    t.end_version(T, &rows[0], cid, LockMode::ForNoKeyUpdate);
    t.kv("DELETE").delete(&row_key(T, 1)).unwrap();
    t.commit().unwrap();
    assert_eq!(reader.version_state(T, &rows[0]), (xid, 0));
    reader.rollback().unwrap();
    let after = begin(&e, &b);
    assert_eq!(after.version_state(T, &rows[0]), (0, rows[0].cid));
    after.rollback().unwrap();
}

#[test]
fn a_version_written_and_ended_by_one_transaction_has_a_combo_command() {
    let (_vfs, e) = new_engine();
    let s = session(&e);
    let mut t = begin(&e, &s);
    let _ = t.next_command().unwrap();
    let (_, v) = insert(&mut t);
    let cid = t.next_command().unwrap();
    assert_eq!((v.cid, cid), (1, 2));
    t.end_version(T, &v, cid, LockMode::ForNoKeyUpdate);
    // PG numbers the (1, 2) pair 0.
    assert_eq!(t.version_state(T, &v), (t.xid().unwrap().0, 0));
}

#[test]
fn an_update_keeps_the_lock_of_its_own_transaction() {
    let (_vfs, e) = new_engine();
    let s = session(&e);
    let mut t = begin(&e, &s);
    let (rowid, v) = insert(&mut t);
    t.commit().unwrap();
    let mut t = begin(&e, &s);
    t.lock_version(T, &v, LockMode::ForUpdate);
    assert_eq!(t.version_state(T, &v), (t.xid().unwrap().0, v.cid));
    let new = update(&mut t, rowid, &v);
    assert_eq!(new.xmax, t.xid().unwrap().0);
    let newer = update(&mut t, rowid, &new);
    assert_eq!(newer.xmax, t.xid().unwrap().0);
}

#[test]
fn a_new_storage_numbers_slots_from_one_unless_rolled_back() {
    let (_vfs, e) = new_engine();
    let s = session(&e);
    let mut t = begin(&e, &s);
    insert(&mut t);
    insert(&mut t);
    t.commit().unwrap();

    let mut t = begin(&e, &s);
    t.savepoint("s").unwrap();
    t.new_storage(T);
    assert_eq!(insert(&mut t).1.slot, 1);
    t.rollback_to_savepoint("s").unwrap();
    assert_eq!(insert(&mut t).1.slot, 3);
    t.rollback().unwrap();

    let mut t = begin(&e, &s);
    t.new_storage(T);
    let (rowid, header) = insert(&mut t);
    assert_eq!(header.slot, 1);
    assert!(rowid > 2, "row ids are never reused");
    t.commit().unwrap();
    let mut t = begin(&e, &s);
    assert_eq!(insert(&mut t).1.slot, 2);
}

/// A transaction that keeps its snapshot reads the catalog and sequence spaces, the catalog version and a
/// changed relation elsewhere (amendment `pgarbor-core-later-catalog`), by key and in scans over all of them.
#[test]
fn a_kept_snapshot_reads_the_catalog_as_of_the_statement() {
    use pgarbor_common::KvRead;
    use pgarbor_core::later::StorageChange;
    use pgarbor_core::IsolationLevel;
    use std::ops::Bound;

    let (_vfs, e) = new_engine();
    let (one, two) = (session(&e), session(&e));
    let catalog = |name: &[u8]| [b"\0\0\0\x01", name].concat();
    let version = b"\0\0\0\x03cat:version".to_vec();
    let other = b"\0\0\0\x03other".to_vec();
    let rows = |n: u32| row_key(T + n, 1).to_vec();
    let keys = [catalog(b"a"), catalog(b"b"), version, other, rows(0), rows(1), rows(2), rows(3)];
    let write = |value: &[u8], keys: &[Vec<u8>], changes: &[(u32, StorageChange)]| {
        let mut t = begin(&e, &two);
        for key in keys {
            t.kv("INSERT").put(key, value).unwrap();
        }
        for (relation, change) in changes {
            t.note_storage_change(*relation, change.clone());
        }
        t.commit().unwrap();
    };
    write(b"old", &[&keys[..1], &keys[2..]].concat(), &[]);
    let options = TxnOptions { kind: TxnKind::Explicit, isolation: IsolationLevel::RepeatableRead, ..TxnOptions::default() };
    let mut reader = e.begin(&one, &options).unwrap();
    reader.begin_statement().unwrap();
    write(b"new", &keys, &[(T + 1, StorageChange::Emptied), (T + 2, StorageChange::Frozen)]);

    let seen = |reader: &mut Txn, lower: Bound<&[u8]>, upper: Bound<&[u8]>| -> Vec<(Vec<u8>, Vec<u8>)> {
        reader.kv("SELECT").scan(lower, upper).unwrap().map(|r| r.unwrap()).filter(|(k, _)| keys.contains(k)).collect()
    };
    let all = |reader: &mut Txn| seen(reader, Bound::Unbounded, Bound::Unbounded);
    let expect = |values: [Option<&str>; 8]| -> Vec<(Vec<u8>, Vec<u8>)> {
        keys.iter().zip(values).filter_map(|(k, v)| Some((k.clone(), v?.as_bytes().to_vec()))).collect()
    };
    let (old, new) = (Some("old"), Some("new"));
    // The running statement keeps what it began with.
    assert_eq!(all(&mut reader), expect([old, None, old, old, old, old, old, old]));
    reader.begin_statement().unwrap();
    let later = expect([new, new, new, old, old, None, new, old]);
    assert_eq!(all(&mut reader), later);
    for key in &keys {
        let value = later.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone());
        assert_eq!(reader.kv("SELECT").get(key).unwrap(), value, "{key:?}");
    }
    let from = seen(&mut reader, Bound::Excluded(&keys[1]), Bound::Included(&keys[6]));
    assert_eq!(from, later[2..6]);
    let before = reader.snapshot_with_catalog().expect("a later catalog");
    assert_eq!(before.get(&keys[0]).unwrap(), Some(b"old".to_vec()));
    assert_eq!(before.get(&keys[5]).unwrap(), Some(b"old".to_vec()));
}

/// `combocid`: a row lock keeps the command id that a rolled back delete left on the version.
#[test]
fn a_row_lock_keeps_the_command_of_a_rolled_back_delete() {
    let (_vfs, e) = new_engine();
    let s = session(&e);
    let mut t = begin(&e, &s);
    let (_, v) = insert(&mut t);
    t.commit().unwrap();
    let mut t = begin(&e, &s);
    let _ = t.next_command().unwrap();
    let cid = t.next_command().unwrap();
    t.end_version(T, &v, cid, LockMode::ForUpdate);
    t.rollback().unwrap();
    let mut t = begin(&e, &s);
    t.lock_version(T, &v, LockMode::ForUpdate);
    assert_eq!(t.version_state(T, &v), (t.xid().unwrap().0, cid));
    t.rollback().unwrap();
}

/// The autovacuum that a committed DELETE calls for must not still find it running (PG leaves the process
/// array before it reports its counts). The lock of the server statistics stops the commit between the two.
#[test]
fn a_commit_holds_no_dead_row_once_its_counts_can_be_read() {
    let (_vfs, e) = new_engine();
    let (deleter, vacuum) = (session(&e), session(&e));
    let mut t = begin(&e, &deleter);
    let xid = t.write_xid();
    insert(&mut t);
    t.stats().changed(1, T, 0, 0, 1);
    let v = begin(&e, &vacuum);
    let scope = (deleter.shared().branch, deleter.shared().database_oid);
    let (release, blocked) = std::sync::mpsc::channel::<()>();
    let (held, holding) = std::sync::mpsc::channel::<()>();
    let engine = Arc::clone(&e);
    let blocker = std::thread::spawn(move || {
        engine.stats().server().update_database(scope, |_| {
            held.send(()).unwrap();
            let _ = blocked.recv();
        });
    });
    holding.recv().unwrap();
    let commit = std::thread::spawn(move || t.commit().map(|_| ()));
    let start = std::time::Instant::now();
    while e.stats().relation(scope, T).is_none() {
        assert!(start.elapsed() < std::time::Duration::from_secs(10), "no counts");
        std::thread::yield_now();
    }
    let horizon = v.vacuum_removable_before(false);
    release.send(()).unwrap();
    blocker.join().unwrap();
    commit.join().unwrap().unwrap();
    v.rollback().expect("rollback");
    assert!(horizon > xid, "{horizon} {xid}");
}
