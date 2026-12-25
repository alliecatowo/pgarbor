//! Integration tests for Wave 12 Lane 12A:
//! - Direct O(log N) binary-search B+tree point lookups (`btree::read::get`)
//! - Same-size inline leaf replacement and single-child internal pointer replacement fast paths
//! - Concurrent 8-client `UPDATE bench_accounts SET b = b + 1 WHERE id = ...` integrity & reopen

use pgarbor::{Database, OpenOptions, SessionOptions};
use pgarbor_common::KvRead;
use pgarbor_storage::{Container, CreateOptions, NoNestedRoots, SyncMode, VerifyLevel, WriteBatch};
use pgarbor_types::Datum;
use std::collections::BTreeMap;
use std::sync::Arc;

#[test]
fn wave12_12a_storage_fast_paths_and_direct_get_verify_clean() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("w12a_btree.pga");
    let copts = CreateOptions {
        page_size: 8192,
        sync: SyncMode::Off,
        ..CreateOptions::default()
    };
    let c = Container::create(&path, &copts).unwrap();

    // Build a multi-level tree with inline values and one overflow value.
    let mut model: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
    let mut w = c.begin_write().unwrap();
    let mut root = w.directory_root();
    let mut init_batch = WriteBatch::new();
    for i in 0..2500u32 {
        let k = format!("acc-{i:06}").into_bytes();
        let v = if i == 1234 {
            vec![0xAB; 5000]
        } else {
            format!("bal-{i:06}-00000000").into_bytes()
        };
        init_batch.put(&k, &v);
        model.insert(k, v);
    }
    root = w.apply(root, &init_batch).unwrap();
    w.set_directory_root(root);
    w.commit().unwrap();

    // Apply a batch >= ONE_WALK_MIN (16) with same-size inline replaces hitting the direct
    // leaf in-place + internal single-child pointer replace fast paths.
    let mut w = c.begin_write().unwrap();
    let mut root = w.directory_root();
    let mut same_batch = WriteBatch::new();
    for i in 100..120u32 {
        let k = format!("acc-{i:06}").into_bytes();
        let v = format!("bal-{i:06}-11111111").into_bytes();
        same_batch.put(&k, &v);
        model.insert(k, v);
    }
    root = w.apply(root, &same_batch).unwrap();
    w.set_directory_root(root);
    w.commit().unwrap();

    // Also exercise single-key same-size inline replace via `put` (`leaf_splice` fast path).
    let mut w = c.begin_write().unwrap();
    let mut root = w.directory_root();
    for i in [0u32, 500, 1233, 2499] {
        let k = format!("acc-{i:06}").into_bytes();
        let v = format!("bal-{i:06}-22222222").into_bytes();
        root = w.put(root, &k, &v).unwrap().root;
        model.insert(k, v);
    }
    w.set_directory_root(root);
    w.commit().unwrap();

    // Verify every key and several misses via Snapshot direct binary-search lookups.
    let snap = c.snapshot();
    let dir_tree = snap.directory();
    for (k, v) in &model {
        assert_eq!(dir_tree.get(k).unwrap().as_deref(), Some(v.as_slice()));
    }
    for miss in [&b""[..], b"acc-", b"acc-001234a", b"acc-999999"] {
        assert_eq!(dir_tree.get(miss).unwrap(), None);
    }
    drop(dir_tree);
    drop(snap);

    // Doctor verification must find zero structural issues.
    let report = c.verify(&NoNestedRoots, VerifyLevel::Full).unwrap();
    assert!(report.is_ok(), "unexpected doctor issues: {:?}", report.issues);
    c.close().unwrap();
    drop(c);

    let reopened = Container::open(
        &path,
        &pgarbor_storage::OpenOptions {
            read_only: true,
            sync: SyncMode::Full,
            verify: VerifyLevel::Full,
            ..pgarbor_storage::OpenOptions::default()
        },
    )
    .unwrap();
    let snap = reopened.snapshot();
    let dir_tree = snap.directory();
    assert_eq!(dir_tree.get(b"acc-000105").unwrap().as_deref(), Some(&b"bal-000105-11111111"[..]));
    assert_eq!(dir_tree.get(b"acc-001234").unwrap().as_deref(), Some(&vec![0xAB; 5000][..]));
    assert_eq!(dir_tree.get(b"acc-002499").unwrap().as_deref(), Some(&b"bal-002499-22222222"[..]));
    drop(dir_tree);
    drop(snap);
    reopened.close().unwrap();
    drop(reopened);
}

#[test]
fn wave12_12a_concurrent_8_client_updates_exact_and_durable() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("w12a_8c.pga");
    let db = Arc::new(Database::create(&path, OpenOptions::default()).unwrap());
    let mut setup = db.session("main", SessionOptions::default()).unwrap();
    setup
        .simple_query("CREATE TABLE bench_accounts (id int PRIMARY KEY, b int NOT NULL);")
        .unwrap();
    setup
        .simple_query("INSERT INTO bench_accounts SELECT g, 0 FROM generate_series(1, 500) g;")
        .unwrap();
    setup.simple_query("CHECKPOINT;").unwrap();
    drop(setup);

    let threads: Vec<_> = (0..8u32)
        .map(|tid| {
            let db = Arc::clone(&db);
            std::thread::spawn(move || {
                let mut s = db.session("main", SessionOptions::default()).unwrap();
                s.simple_query("SET synchronous_commit = off;").unwrap();
                for i in 0..100u32 {
                    let id = ((tid * 37 + i * 23) % 500) + 1;
                    s.simple_query(&format!("UPDATE bench_accounts SET b = b + 1 WHERE id = {id};"))
                        .unwrap();
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }

    let mut check = db.session("main", SessionOptions::default()).unwrap();
    check.simple_query("CHECKPOINT;").unwrap();
    let live = check
        .simple_query("SELECT count(*), sum(b) FROM bench_accounts;")
        .unwrap();
    assert_eq!(live[0].result.rows()[0][0], Datum::Int8(500));
    assert_eq!(live[0].result.rows()[0][1], Datum::Int8(8 * 100));
    drop(check);
    db.close().unwrap();
    drop(db);

    let reopened = Database::open(
        &path,
        OpenOptions {
            read_only: true,
            sync: SyncMode::Full,
            verify: VerifyLevel::Full,
            ..OpenOptions::default()
        },
    )
    .unwrap();
    let mut rs = reopened.session("main", SessionOptions::default()).unwrap();
    let out = rs
        .simple_query("SELECT count(*), sum(b) FROM bench_accounts;")
        .unwrap();
    assert_eq!(out[0].result.rows()[0][0], Datum::Int8(500));
    assert_eq!(out[0].result.rows()[0][1], Datum::Int8(8 * 100));
    drop(rs);
    reopened.close().unwrap();
    drop(reopened);
}
