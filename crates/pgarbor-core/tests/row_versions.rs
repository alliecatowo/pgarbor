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
    let (rowid, slot, moved) = t.alloc_rows(T, 1).unwrap().row(0);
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
    assert_eq!((rowid, header.slot), (2, 3));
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
