//! One transaction over a database's tree plus the shared-catalog tree (amendment pgarbor-core-05).
use pgarbor_branches::{directory, BranchRef, DatabaseRoot, POSTGRES_DATABASE_OID};
use pgarbor_common::{KvRead, KvWrite, Oid};
use pgarbor_core::options::{EngineOptions, SessionRequest};
use pgarbor_core::session::SessionHandle;
use pgarbor_core::types::{LockOutcome, TxnOptions, WaitPolicy};
use pgarbor_core::{Engine, LockMode, Txn};
use pgarbor_storage::{MemVfs, SyncMode};
use std::ops::Bound;
use std::path::Path;
use std::sync::Arc;

const OTHER: Oid = 16384;
const ROLE: &[u8] = &[0, 0, 0, 1, b'a', 0, 0, 0x50, 0];
const TABLE: &[u8] = &[0, 0, 0, 1, b'r', 0, 0, 0x50, 1];

fn engine() -> Arc<Engine> {
    let opts = EngineOptions { vfs: Some(Arc::new(MemVfs::new())), sync: SyncMode::Off, ..Default::default() };
    let engine = Engine::create(Path::new("/t/shared.pga"), &opts).unwrap();
    let main = engine.branches().get(&BranchRef::name("main")).unwrap();
    engine
        .branches()
        .write(|dir, _| {
            let mut record = directory::load_record(&*dir, &main.id)?.unwrap();
            record.extra_databases.push(DatabaseRoot { db_oid: OTHER, root: record.data_root });
            directory::store_record(dir, &record)
        })
        .unwrap();
    engine
}

fn session(engine: &Arc<Engine>, database: Oid) -> SessionHandle {
    engine
        .attach_session(&SessionRequest {
            branch: BranchRef::name("main"),
            database_oid: database,
            database_name: "d".into(),
            user: "postgres".into(),
            authenticated_role: 10,
            application_name: String::new(),
            client_addr: None,
            client_port: None,
            server_addr: None,
            server_port: None,
            cancel_key_len: 4,
            internal: false,
            autovacuum: false,
            ssl: None,
        })
        .unwrap()
}

fn begin(engine: &Arc<Engine>, session: &SessionHandle) -> Txn {
    let mut txn = engine.begin(session, &TxnOptions::default()).unwrap();
    txn.begin_statement().unwrap();
    txn
}

fn keys(txn: &mut Txn) -> Vec<Vec<u8>> {
    let kv = txn.kv("SELECT");
    kv.scan(Bound::Included(&[0, 0, 0, 1][..]), Bound::Excluded(&[0, 0, 0, 2][..]))
        .unwrap()
        .map(|r| r.unwrap().0)
        .collect()
}

#[test]
fn shared_keys_live_in_the_shared_tree() {
    let engine = engine();
    let (main, other) = (session(&engine, POSTGRES_DATABASE_OID), session(&engine, OTHER));

    let mut txn = begin(&engine, &other);
    txn.kv("CREATE ROLE").put(ROLE, b"r").unwrap();
    txn.kv("CREATE TABLE").put(TABLE, b"t").unwrap();
    txn.rollback().unwrap();
    assert!(keys(&mut begin(&engine, &main)).is_empty());
    assert!(keys(&mut begin(&engine, &other)).is_empty());

    let mut txn = begin(&engine, &other);
    txn.kv("CREATE ROLE").put(ROLE, b"r").unwrap();
    txn.kv("CREATE TABLE").put(TABLE, b"t").unwrap();
    assert_eq!(keys(&mut txn), [ROLE.to_vec(), TABLE.to_vec()]);
    txn.commit().unwrap();
    assert_eq!(keys(&mut begin(&engine, &main)), [ROLE.to_vec()]);
    let mut txn = begin(&engine, &other);
    assert_eq!(keys(&mut txn), [ROLE.to_vec(), TABLE.to_vec()]);
    assert_eq!(txn.kv("SELECT").get(ROLE).unwrap(), Some(b"r".to_vec()));
}

#[test]
fn a_transaction_moves_only_the_roots_it_changed() {
    let engine = engine();
    let other = session(&engine, OTHER);
    let roots = || {
        let record = engine.branches().get(&BranchRef::name("main")).unwrap();
        (record.data_root, record.database_root(OTHER).unwrap())
    };
    let start = roots();

    let mut txn = begin(&engine, &other);
    txn.kv("CREATE ROLE").put(ROLE, b"r").unwrap();
    txn.kv("CREATE TABLE").put(TABLE, b"t").unwrap();
    txn.rollback().unwrap();
    assert_eq!(roots(), start);

    let mut txn = begin(&engine, &other);
    txn.kv("CREATE TABLE").put(TABLE, b"t").unwrap();
    txn.commit().unwrap();
    let local = roots();
    assert_eq!(local.0, start.0);
    assert_ne!(local.1, start.1);

    let mut txn = begin(&engine, &other);
    txn.kv("CREATE ROLE").put(ROLE, b"r").unwrap();
    txn.commit().unwrap();
    let shared = roots();
    assert_ne!(shared.0, local.0);
    assert_eq!(shared.1, local.1);
}

#[test]
fn latest_and_frozen_reads_see_the_shared_tree() {
    let engine = engine();
    let (main, other) = (session(&engine, POSTGRES_DATABASE_OID), session(&engine, OTHER));
    let bounds = (Bound::Included(&[0, 0, 0, 1][..]), Bound::Excluded(&[0, 0, 0, 2][..]));
    let mut reader = begin(&engine, &other);
    let frozen = reader.kv("SELECT").freeze().unwrap();

    let mut writer = begin(&engine, &main);
    writer.kv("CREATE ROLE").put(ROLE, b"r").unwrap();
    writer.commit().unwrap();
    assert_eq!(reader.scan_latest(bounds.0, bounds.1, 10).unwrap(), [(ROLE.to_vec(), b"r".to_vec())]);
    assert!(!reader.snapshot_matches_head(Some(&[TABLE, ROLE])).unwrap());
    assert!(reader.snapshot_matches_head(Some(&[TABLE])).unwrap());

    reader.begin_statement().unwrap();
    assert!(reader.kv("SELECT").scan_frozen(&frozen, bounds.0, bounds.1).unwrap().is_empty());
    let frozen = reader.kv("SELECT").freeze().unwrap();
    assert_eq!(reader.kv("SELECT").scan_frozen(&frozen, bounds.0, bounds.1).unwrap(), [(ROLE.to_vec(), b"r".to_vec())]);
}

#[test]
fn shared_keys_lock_across_databases() {
    let engine = engine();
    let (main, other) = (session(&engine, POSTGRES_DATABASE_OID), session(&engine, OTHER));
    let mut a = begin(&engine, &main);
    let mut b = begin(&engine, &other);
    for key in [ROLE, TABLE] {
        a.lock_key(key, LockMode::ForUpdate, WaitPolicy::NoWait).unwrap();
    }
    assert!(matches!(
        b.lock_key(ROLE, LockMode::ForUpdate, WaitPolicy::SkipLocked),
        Ok(LockOutcome::NotAvailable)
    ));
    assert!(matches!(
        b.lock_key(TABLE, LockMode::ForUpdate, WaitPolicy::SkipLocked),
        Ok(LockOutcome::Unchanged)
    ));
}

#[test]
fn a_guarded_write_of_a_shared_key_reaches_the_shared_tree() {
    let engine = engine();
    let (main, other) = (session(&engine, POSTGRES_DATABASE_OID), session(&engine, OTHER));
    let mut txn = begin(&engine, &other);
    txn.write_if_unchanged(ROLE, Some(b"r"), &[ROLE]).unwrap();
    txn.commit().unwrap();
    assert_eq!(begin(&engine, &main).kv("SELECT").get(ROLE).unwrap(), Some(b"r".to_vec()));
}
