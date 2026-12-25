//! Integration tests for Wave 10 Lane 10A (storage/pager non-blocking flush_durable,
//! 64 MiB deferred threshold, in-flight readability, checkpointer wakeup, and lock-free
//! `branch_head` before `FEATURE_HISTORY_RECLAIM`).

use pgarbor::{Database, OpenOptions, SessionOptions};
use pgarbor_branches::POSTGRES_DATABASE_OID;
use pgarbor_storage::pager::pager::{DEFERRED_FLUSH_BYTES, DEFERRED_WAKE_BYTES};
use pgarbor_storage::{SyncMode, VerifyLevel};
use pgarbor_types::Datum;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[test]
fn wave10_10a_deferred_constants_and_branch_head_pin_transition() {
    assert_eq!(DEFERRED_FLUSH_BYTES, 64 * 1024 * 1024);
    assert_eq!(DEFERRED_WAKE_BYTES, 32 * 1024 * 1024);

    let db = Database::in_memory().unwrap();
    let engine = db.engine();
    let main_id = engine
        .branches()
        .get(&pgarbor_branches::BranchRef::name("main"))
        .unwrap()
        .id;

    // Without FEATURE_HISTORY_RECLAIM, branch_head skips RootPinGuard allocation.
    let h1 = engine.branch_head(&main_id, POSTGRES_DATABASE_OID).unwrap();
    assert!(h1.pin.is_none());

    // Once a history entry is recorded, FEATURE_HISTORY_RECLAIM activates atomic root pinning.
    engine.record_history_entry(&main_id, 1_700_000_000_000_000).unwrap();
    let h2 = engine.branch_head(&main_id, POSTGRES_DATABASE_OID).unwrap();
    assert!(h2.pin.is_some());

    db.close().unwrap();
}

#[test]
fn wave10_10a_concurrent_8_client_sync_off_updates_remain_consistent_and_durable() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("w10a_8c.pga");
    let db = Arc::new(Database::create(&path, OpenOptions::default()).unwrap());
    let mut setup = db.session("main", SessionOptions::default()).unwrap();
    setup
        .simple_query("CREATE TABLE accounts (id int PRIMARY KEY, v int NOT NULL);")
        .unwrap();
    setup
        .simple_query("INSERT INTO accounts SELECT g, 0 FROM generate_series(1, 200) g;")
        .unwrap();
    setup.simple_query("CHECKPOINT;").unwrap();
    drop(setup);

    let threads: Vec<_> = (0..8u32)
        .map(|tid| {
            let db = Arc::clone(&db);
            std::thread::spawn(move || {
                let mut s = db.session("main", SessionOptions::default()).unwrap();
                s.simple_query("SET synchronous_commit = off;").unwrap();
                for i in 0..80u32 {
                    let id = ((tid * 37 + i * 13) % 200) + 1;
                    s.simple_query(&format!("UPDATE accounts SET v = v + 1 WHERE id = {id};"))
                        .unwrap();
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }

    // Background checkpointer must drain all deferred commits cleanly.
    let deadline = Instant::now() + Duration::from_secs(3);
    while db.engine().container().has_pending_durable() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!db.engine().container().has_pending_durable());
    assert_eq!(db.engine().container().snapshot().pager().deferred_page_count(), 0);

    // Syncing CHECKPOINT + reopen with full verification must preserve exact total delta (8 * 80).
    let mut check = db.session("main", SessionOptions::default()).unwrap();
    check.simple_query("CHECKPOINT;").unwrap();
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
        .simple_query("SELECT count(*), sum(v) FROM accounts;")
        .unwrap();
    assert_eq!(out[0].result.rows()[0][0], Datum::Int8(200));
    assert_eq!(out[0].result.rows()[0][1], Datum::Int8(640));
    drop(rs);
    reopened.close().unwrap();
}

#[test]
fn wave10_10a_sync_commit_on_interleaves_with_deferred_flushes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("w10a_mix.pga");
    let db = Database::create(&path, OpenOptions::default()).unwrap();
    let mut s_off = db.session("main", SessionOptions::default()).unwrap();
    let mut s_on = db.session("main", SessionOptions::default()).unwrap();
    s_off
        .simple_query("CREATE TABLE mix (id int PRIMARY KEY, v int);")
        .unwrap();
    s_off.simple_query("SET synchronous_commit = off;").unwrap();
    for i in 1..=20 {
        s_off
            .simple_query(&format!("INSERT INTO mix VALUES ({i}, {i});"))
            .unwrap();
    }
    assert!(db.engine().container().has_pending_durable());

    // A syncing commit must flush all earlier deferred commits in one barrier.
    s_on.simple_query("INSERT INTO mix VALUES (21, 21);").unwrap();
    assert!(!db.engine().container().has_pending_durable());
    assert_eq!(db.engine().container().snapshot().pager().deferred_page_count(), 0);

    let copy_path = dir.path().join("w10a_mix_copy.pga");
    std::fs::copy(&path, &copy_path).unwrap();
    let reopened = Database::open(
        &copy_path,
        OpenOptions {
            read_only: true,
            verify: VerifyLevel::Full,
            ..OpenOptions::default()
        },
    )
    .unwrap();
    let mut rs = reopened.session("main", SessionOptions::default()).unwrap();
    let out = rs.simple_query("SELECT count(*), sum(v) FROM mix;").unwrap();
    assert_eq!(out[0].result.rows()[0][0], Datum::Int8(21));
    assert_eq!(out[0].result.rows()[0][1], Datum::Int8(231));
    drop(rs);
    reopened.close().unwrap();
    drop(s_off);
    drop(s_on);
    db.close().unwrap();
}
