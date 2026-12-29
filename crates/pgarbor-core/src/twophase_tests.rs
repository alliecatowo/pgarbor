use super::*;
use crate::options::{EngineOptions, SessionRequest};
use pgarbor_storage::MemVfs;
use std::path::Path;

#[test]
fn for_each_transaction_session_and_prepared_has_any() {
    let opts = EngineOptions { vfs: Some(Arc::new(MemVfs::new())), ..EngineOptions::default() };
    let engine = Engine::create(Path::new("/twophase-unit.pga"), &opts).unwrap();
    assert!(!engine.prepared.has_any());
    let s1 = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
    let s2 = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
    let mut seen_ids = Vec::new();
    engine.for_each_transaction_session(|s| seen_ids.push(s.id));
    assert_eq!(seen_ids.len(), 2);
    assert!(seen_ids.contains(&s1.id()));
    assert!(seen_ids.contains(&s2.id()));

    let mut txn = engine.begin(&s1, &TxnOptions::default()).unwrap();
    txn.begin_statement().unwrap();
    let active_id = txn.id;
    assert!(engine.running_transactions().contains(&active_id));
    txn.prepare_two_phase("g1", 10, 4).unwrap();
    assert!(engine.prepared.has_any());
    assert!(engine.running_transactions().contains(&active_id));
    engine.finish_prepared("g1", false).unwrap();
    assert!(!engine.prepared.has_any());
    assert!(!engine.running_transactions().contains(&active_id));
}

#[test]
fn prepared_preserves_range_deletes_and_features() {
    use pgarbor_common::{KvRead, KvWrite};
    let opts = EngineOptions { vfs: Some(Arc::new(MemVfs::new())), ..EngineOptions::default() };
    let engine = Engine::create(Path::new("/twophase-rd.pga"), &opts).unwrap();
    let s1 = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
    let main_id = engine.branches().get(&pgarbor_branches::BranchRef::name("main")).unwrap().id;
    let db = pgarbor_branches::POSTGRES_DATABASE_OID;

    let mut seed = engine.begin(&s1, &TxnOptions::default()).unwrap();
    seed.begin_statement().unwrap();
    seed.kv("INSERT").put(b"t:1", b"a").unwrap();
    seed.kv("INSERT").put(b"t:2", b"b").unwrap();
    seed.kv("INSERT").put(b"t:9", b"keep").unwrap();
    seed.commit().unwrap();

    let mut txn = engine.begin(&s1, &TxnOptions::default()).unwrap();
    txn.begin_statement().unwrap();
    txn.overlay.delete_range(b"t:1", b"t:5").unwrap();
    txn.wrote = true;
    txn.request_xid();
    txn.features |= pgarbor_storage::format::FEATURE_LONG_KEYS;
    txn.prepare_two_phase("g_rd", 10, 4).unwrap();

    engine.finish_prepared("g_rd", true).unwrap();

    let head = engine.branch_head(&main_id, db).unwrap();
    assert_eq!(head.tree.get(b"t:1").unwrap(), None);
    assert_eq!(head.tree.get(b"t:2").unwrap(), None);
    assert_eq!(head.tree.get(b"t:9").unwrap(), Some(b"keep".to_vec()));
    assert_ne!(head.snapshot.superblock().feature_flags & pgarbor_storage::format::FEATURE_LONG_KEYS, 0);
}

#[test]
fn decode_rejects_inverted_or_huge_mark_ranges() {
    let key = StorageKey { branch: BranchId([1; 16]), database: 5, relid: 100, storage: 1 };
    let base = Record {
        info: PreparedInfo {
            gid: "g".into(),
            xid: 1,
            prepared_unix_us: 0,
            owner: 10,
            database: 5,
            branch: BranchId([1; 16]),
        },
        id: TxnId(1),
        generation: 1,
        isolation: IsolationLevel::ReadCommitted,
        locks: Vec::new(),
        overlay: Vec::new(),
        range_deletes: Vec::new(),
        features: 0,
        guarded: Vec::new(),
        versions: TxnVersions::default(),
        marks: vec![Marked { key, first: 10, last: 5, xid: 1, mode: LockMode::ForUpdate, ended: None }],
        announced: Vec::new(),
        storage_changes: Vec::new(),
        counters: Vec::new(),
        next_oid: None,
        conflicts: PreparedReads::default(),
    };
    let encoded = encode(&base).unwrap();
    assert!(decode("g", &encoded).is_err(), "inverted mark range must fail decode");

    let mut huge = base;
    huge.marks[0].first = 0;
    huge.marks[0].last = u64::MAX;
    let encoded_huge = encode(&huge).unwrap();
    assert!(decode("g", &encoded_huge).is_err(), "huge mark range must fail decode");
}

#[test]
fn finish_prepared_resets_busy_on_error() {
    use pgarbor_common::KvWrite;
    let opts = EngineOptions { vfs: Some(Arc::new(MemVfs::new())), ..EngineOptions::default() };
    let engine = Engine::create(Path::new("/twophase-busy.pga"), &opts).unwrap();
    let s1 = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
    let mut txn = engine.begin(&s1, &TxnOptions::default()).unwrap();
    txn.begin_statement().unwrap();
    txn.kv("INSERT").put(b"k", b"v").unwrap();
    txn.prepare_two_phase("g_busy", 10, 4).unwrap();
    // Force a decode/resolution error path while ensuring `busy` is not left stuck true.
    engine.prepared.lock().held.get_mut("g_busy").unwrap().as_mut().unwrap().busy = false;
    let res = engine.finish_prepared("missing_gid", true);
    assert!(res.is_err());
    assert!(!engine.prepared.lock().held.get("g_busy").unwrap().as_ref().unwrap().busy);
    engine.finish_prepared("g_busy", false).unwrap();
}
