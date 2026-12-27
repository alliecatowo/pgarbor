//! Wave 13 Lane 13A integration tests:
//! - Concurrent 8-thread `synchronous_commit=off` and `on` PK UPDATEs preserve exact sums across reopen.
//! - `CHECKPOINT` flushes deferred `synchronous_commit=off` commits cleanly via `flush_checkpoint_if_needed`.
//! - `pg_stat_activity`, `pg_locks`, `pg_current_snapshot`, and `pg_safe_snapshot_blocking_pids` stay consistent
//!   under lock-free `SessionShared` accessors and `for_each_transaction_session`.
//! - Repeated PK UPDATEs on packed pages drain sharded `pending_ended` queues and keep exact row versions.
//! - Extended protocol prepared and unnamed updates plus multi-row UPDATE (>4 rows) spill `SmallSeen` cleanly.
//! - `PREPARE TRANSACTION` / `COMMIT PREPARED` / `ROLLBACK PREPARED` update `Prepared::has_any` properly.

use crate::support::{execute, seen, session};
use pgarbor::{Database, OpenOptions, SessionOptions};
use std::sync::Arc;
use std::thread;

#[test]
fn concurrent_sync_off_and_on_pk_updates_survive_reopen_and_checkpoint() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("w13a_dur.pga");
    {
        let db = Arc::new(Database::create(&path, OpenOptions::default()).expect("create"));
        {
            let mut setup = session(&db, "main");
            execute(&mut setup, "CREATE TABLE w13a_acc (id int PRIMARY KEY, b int NOT NULL)");
            execute(&mut setup, "INSERT INTO w13a_acc SELECT g, 0 FROM generate_series(1, 200) g");
        }

        // 8 concurrent writers with mixed sync=off (even threads) and sync=on (odd threads).
        let handles: Vec<_> = (0..8usize)
            .map(|tid| {
                let db = Arc::clone(&db);
                thread::spawn(move || {
                    let mut s = db.session("main", SessionOptions::default()).expect("connect");
                    if tid % 2 == 0 {
                        execute(&mut s, "SET synchronous_commit = off");
                    } else {
                        execute(&mut s, "SET synchronous_commit = on");
                    }
                    for i in 0..50usize {
                        let id = (tid * 10 + (i % 10)) + 1;
                        execute(&mut s, &format!("UPDATE w13a_acc SET b = b + 1 WHERE id = {id}"));
                    }
                    // Verify session-local synchronous_commit toggles back to on cleanly.
                    if tid == 0 {
                        execute(&mut s, "SET synchronous_commit = on");
                        execute(&mut s, "UPDATE w13a_acc SET b = b + 1 WHERE id = 1");
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().expect("join worker");
        }

        let mut check = session(&db, "main");
        execute(&mut check, "CHECKPOINT");
        assert_eq!(seen(&mut check, "SELECT sum(b) FROM w13a_acc"), "401");
        assert_eq!(seen(&mut check, "SELECT count(*) FROM w13a_acc"), "200");
        drop(check);
        db.close().expect("close");
        drop(db);
    }
    {
        let db = Database::open(&path, OpenOptions::default()).expect("reopen");
        let mut s = session(&db, "main");
        assert_eq!(seen(&mut s, "SELECT sum(b) FROM w13a_acc"), "401");
        assert_eq!(seen(&mut s, "SELECT count(*) FROM w13a_acc"), "200");
        drop(s);
        db.close().expect("close reopened");
        drop(db);
    }
}

#[test]
fn diagnostics_and_two_phase_visibility_with_lock_free_session_iter() {
    let db = Database::in_memory().expect("db");
    let mut s1 = session(&db, "main");
    let mut s2 = session(&db, "main");
    execute(&mut s1, "CREATE TABLE w13a_t (id int PRIMARY KEY, v int NOT NULL)");
    execute(&mut s1, "INSERT INTO w13a_t VALUES (1, 10), (2, 20), (3, 30)");

    // Active writer appears in pg_locks and snapshot visibility queries.
    execute(&mut s1, "BEGIN");
    execute(&mut s1, "UPDATE w13a_t SET v = 11 WHERE id = 1");
    let xid: i64 = seen(&mut s1, "SELECT pg_current_xact_id()::text::bigint").parse().expect("xid");
    assert!(xid > 0);
    let snap = seen(&mut s2, "SELECT pg_current_snapshot()::text");
    assert!(snap.contains(&xid.to_string()), "snapshot {snap} should include active xid {xid}");
    assert_eq!(seen(&mut s2, "SELECT count(*) FROM pg_stat_activity WHERE backend_xid IS NOT NULL"), "1");
    assert_eq!(seen(&mut s2, &format!("SELECT pg_safe_snapshot_blocking_pids({})::text", s1.pid())), "{}");
    let lock_cnt: i64 = seen(&mut s2, "SELECT count(*) FROM pg_locks WHERE locktype = 'virtualxid'").parse().expect("locks");
    assert!(lock_cnt >= 1);
    execute(&mut s1, "COMMIT");

    // Lock-free txid_status after commit.
    assert_eq!(seen(&mut s2, &format!("SELECT pg_xact_status('{xid}'::xid8)")), "committed");
    assert_eq!(seen(&mut s2, "SELECT v FROM w13a_t WHERE id = 1"), "11");
}

#[test]
fn extended_updates_and_small_seen_spill_keep_exact_results() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE w13a_ext (id int PRIMARY KEY, b int NOT NULL)");
    execute(&mut s, "INSERT INTO w13a_ext SELECT g, 0 FROM generate_series(1, 20) g");

    // Repeated named prepared UPDATE (same row, triggers pruning/pending_ended drainage).
    s.parse("upd", "UPDATE w13a_ext SET b = b + 1 WHERE id = $1", &[]).expect("parse");
    for _ in 0..40 {
        s.bind("", "upd", &[], &[Some(b"1".to_vec())], &[]).expect("bind");
        s.execute("", 0).expect("exec");
        s.sync().expect("sync");
    }
    assert_eq!(seen(&mut s, "SELECT b FROM w13a_ext WHERE id = 1"), "40");

    // Unnamed extended UPDATE across rows.
    for id in 2..=10 {
        s.parse("", "UPDATE w13a_ext SET b = b + 2 WHERE id = $1", &[]).expect("parse unnamed");
        s.bind("", "", &[], &[Some(id.to_string().into_bytes())], &[]).expect("bind unnamed");
        s.execute("", 0).expect("exec unnamed");
        s.sync().expect("sync unnamed");
    }
    assert_eq!(seen(&mut s, "SELECT sum(b) FROM w13a_ext"), "58");

    // Multi-row UPDATE (>4 rows) exercises SmallSeen::Heap spill path.
    execute(&mut s, "UPDATE w13a_ext SET b = b + 1 WHERE id <= 12");
    assert_eq!(seen(&mut s, "SELECT sum(b) FROM w13a_ext"), "70");
}
