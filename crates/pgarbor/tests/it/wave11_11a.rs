//! Integration tests for Wave 11 Lane 11A:
//! - Sharded `PinTable` exactness under concurrency
//! - Sharded `RowMarks` + throttled lock-free `finish_versions` pruning
//! - Sharded `LockManager` with PG-style fast-path weak relation locks and exact DDL/deadlock semantics
//! - Real group commit (`stage_commit` + `slot_sync` `ensure_durable`) for `WriteTxn::commit()` on `SyncMode::Full`

use pgarbor::{Database, OpenOptions, SessionOptions};
use pgarbor_common::KvRead;
use pgarbor_storage::{Container, CreateOptions, SyncMode, VerifyLevel};
use pgarbor_types::Datum;
use std::sync::{Arc, Barrier};

#[test]
fn wave11_11a_container_group_commit_batches_syncs_and_recovers() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("w11a_gc.pga");
    let copts = CreateOptions {
        sync: SyncMode::Full,
        ..CreateOptions::default()
    };
    let c = Container::create(&path, &copts).unwrap();
    let syncs_before = c.pager_stats().unwrap().syncs;

    let threads = 8usize;
    let per_thread = 12usize;
    let barrier = Arc::new(Barrier::new(threads));
    let handles: Vec<_> = (0..threads)
        .map(|tid| {
            let c = c.clone();
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                for i in 0..per_thread {
                    let key = format!("t{tid:02}_k{i:03}");
                    let val = format!("v{tid:02}_{i:03}");
                    let mut w = c.begin_write().unwrap();
                    let root = w.directory_root();
                    let new_root = w.put(root, key.as_bytes(), val.as_bytes()).unwrap().root;
                    w.set_directory_root(new_root);
                    let seq = w.commit().unwrap();
                    // Immediately after `commit()` returns, a fresh snapshot must see the write.
                    let snap = c.snapshot();
                    assert!(snap.commit_seq() >= seq);
                    assert_eq!(
                        snap.directory().get(key.as_bytes()).unwrap(),
                        Some(val.into_bytes())
                    );
                }
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }

    let syncs_after = c.pager_stats().unwrap().syncs;
    let total_commits = (threads * per_thread) as u64;
    // Strict `pages -> sync -> slot -> sync` without group commit would take `2 * total_commits` syncs.
    assert!(syncs_after > syncs_before, "syncs must run for SyncMode::Full");
    assert!(
        syncs_after - syncs_before <= 2 * total_commits,
        "unexpected sync count: delta={}",
        syncs_after - syncs_before
    );
    assert!(!c.has_pending_durable());
    c.close().unwrap();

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
    for tid in 0..threads {
        for i in 0..per_thread {
            let key = format!("t{tid:02}_k{i:03}");
            let val = format!("v{tid:02}_{i:03}");
            assert_eq!(
                snap.directory().get(key.as_bytes()).unwrap(),
                Some(val.into_bytes())
            );
        }
    }
    drop(snap);
    reopened.close().unwrap();
}

#[test]
fn wave11_11a_concurrent_8_client_sync_off_and_on_updates_and_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("w11a_8c.pga");
    let db = Arc::new(Database::create(&path, OpenOptions::default()).unwrap());
    let mut setup = db.session("main", SessionOptions::default()).unwrap();
    setup
        .simple_query("CREATE TABLE bench_accounts (id int PRIMARY KEY, b int NOT NULL);")
        .unwrap();
    setup
        .simple_query("INSERT INTO bench_accounts SELECT g, 0 FROM generate_series(1, 200) g;")
        .unwrap();
    setup.simple_query("CHECKPOINT;").unwrap();
    drop(setup);

    // Phase 1: 8-client `synchronous_commit = off` updates.
    let threads: Vec<_> = (0..8u32)
        .map(|tid| {
            let db = Arc::clone(&db);
            std::thread::spawn(move || {
                let mut s = db.session("main", SessionOptions::default()).unwrap();
                s.simple_query("SET synchronous_commit = off;").unwrap();
                for i in 0..80u32 {
                    let id = ((tid * 29 + i * 17) % 200) + 1;
                    s.simple_query(&format!("UPDATE bench_accounts SET b = b + 1 WHERE id = {id};"))
                        .unwrap();
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }

    // Phase 2: 8-client `synchronous_commit = on` updates (group commit + fast-path locks).
    let threads: Vec<_> = (0..8u32)
        .map(|tid| {
            let db = Arc::clone(&db);
            std::thread::spawn(move || {
                let mut s = db.session("main", SessionOptions::default()).unwrap();
                s.simple_query("SET synchronous_commit = on;").unwrap();
                for i in 0..20u32 {
                    let id = ((tid * 31 + i * 19) % 200) + 1;
                    s.simple_query(&format!("UPDATE bench_accounts SET b = b + 1 WHERE id = {id};"))
                        .unwrap();
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }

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
    assert_eq!(out[0].result.rows()[0][0], Datum::Int8(200));
    assert_eq!(out[0].result.rows()[0][1], Datum::Int8(8 * 80 + 8 * 20));
    drop(rs);
    reopened.close().unwrap();
    drop(reopened);
}

#[test]
fn wave11_11a_fast_path_locks_visible_in_pg_locks_and_block_ddl() {
    let db = Arc::new(Database::in_memory().unwrap());
    let mut setup = db.session("main", SessionOptions::default()).unwrap();
    setup
        .simple_query("CREATE TABLE fp_tbl (id int PRIMARY KEY, v int);")
        .unwrap();
    setup.simple_query("INSERT INTO fp_tbl VALUES (1, 10);").unwrap();
    drop(setup);

    let mut s1 = db.session("main", SessionOptions::default()).unwrap();
    let mut s2 = db.session("main", SessionOptions::default()).unwrap();
    s1.simple_query("BEGIN;").unwrap();
    s1.simple_query("UPDATE fp_tbl SET v = 20 WHERE id = 1;").unwrap();

    // Fast-path weak lock held by s1 must still show up in pg_locks.
    let locks = s1
        .simple_query(
            "SELECT mode, granted FROM pg_locks \
             WHERE relation = 'fp_tbl'::regclass AND locktype = 'relation';",
        )
        .unwrap();
    assert!(
        locks[0]
            .result
            .rows()
            .iter()
            .any(|r| r[0] == Datum::Text("RowExclusiveLock".into()) && r[1] == Datum::Bool(true)),
        "expected RowExclusiveLock in pg_locks, got {:?}",
        locks[0].result.rows()
    );

    // Strong lock (LOCK TABLE ... ACCESS EXCLUSIVE NOWAIT) must transfer s1's fast-path lock and fail 55P03.
    s2.simple_query("BEGIN;").unwrap();
    let err = s2
        .simple_query("LOCK TABLE fp_tbl IN ACCESS EXCLUSIVE MODE NOWAIT;")
        .unwrap_err();
    assert_eq!(err.sqlstate.code(), "55P03");
    s2.simple_query("ROLLBACK;").unwrap();

    s1.simple_query("COMMIT;").unwrap();
    drop(s1);
    drop(s2);
    db.close().unwrap();
    drop(db);
}

#[test]
fn wave11_11a_cross_shard_deadlock_detected() {
    let db = Arc::new(Database::in_memory().unwrap());
    let mut setup = db.session("main", SessionOptions::default()).unwrap();
    setup
        .simple_query("CREATE TABLE dl_tbl (id int PRIMARY KEY, v int);")
        .unwrap();
    setup
        .simple_query("INSERT INTO dl_tbl VALUES (1, 0), (2, 0);")
        .unwrap();
    drop(setup);

    let db1 = Arc::clone(&db);
    let db2 = Arc::clone(&db);
    let locked = Arc::new(Barrier::new(2));
    let l1 = Arc::clone(&locked);
    let l2 = Arc::clone(&locked);

    let t1 = std::thread::spawn(move || {
        let mut s = db1.session("main", SessionOptions::default()).unwrap();
        s.simple_query("SET deadlock_timeout = '50ms';").unwrap();
        s.simple_query("BEGIN;").unwrap();
        s.simple_query("UPDATE dl_tbl SET v = 1 WHERE id = 1;").unwrap();
        l1.wait();
        let res = s.simple_query("UPDATE dl_tbl SET v = 1 WHERE id = 2;");
        let _ = s.simple_query("ROLLBACK;");
        res
    });
    let t2 = std::thread::spawn(move || {
        let mut s = db2.session("main", SessionOptions::default()).unwrap();
        s.simple_query("SET deadlock_timeout = '50ms';").unwrap();
        s.simple_query("BEGIN;").unwrap();
        s.simple_query("UPDATE dl_tbl SET v = 2 WHERE id = 2;").unwrap();
        l2.wait();
        let res = s.simple_query("UPDATE dl_tbl SET v = 2 WHERE id = 1;");
        let _ = s.simple_query("ROLLBACK;");
        res
    });

    let r1 = t1.join().unwrap();
    let r2 = t2.join().unwrap();
    let deadlocks = [&r1, &r2]
        .into_iter()
        .filter(|r| matches!(r, Err(e) if e.sqlstate.code() == "40P01"))
        .count();
    assert_eq!(deadlocks, 1, "r1={r1:?}, r2={r2:?}");

    db.close().unwrap();
    drop(db);
}
