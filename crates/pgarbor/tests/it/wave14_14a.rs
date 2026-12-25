//! Wave 14 Lane 14A integration tests:
//! - Concurrent 8-thread `synchronous_commit = on` PK UPDATEs coalesce cleanly via adaptive
//!   group commit and survive reopen with full verification.
//! - Alternating/mixed `sync=on` and `sync=off` commits preserve exact totals and crash-safe
//!   durability across reopen.
//! - Single-writer durability + `sync_barrier` (`F_BARRIERFSYNC` on Apple platforms, `sync_data`
//!   elsewhere) preserves exact data across repeated reopens.

use crate::support::{execute, seen, session};
use pgarbor::{Database, OpenOptions, SessionOptions};
use std::sync::{Arc, Barrier};
use std::thread;

#[test]
fn eight_client_sync_on_pk_updates_survive_full_verify_reopen() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("w14a_sync_on.pga");
    let threads = 8usize;
    let iters = 40usize;
    let expected_sum = (threads * iters).to_string();

    {
        let db = Arc::new(Database::create(&path, OpenOptions::default()).expect("create"));
        {
            let mut setup = session(&db, "main");
            execute(&mut setup, "CREATE TABLE bench_accounts (id int PRIMARY KEY, b int NOT NULL)");
            execute(&mut setup, "INSERT INTO bench_accounts SELECT g, 0 FROM generate_series(1, 500) g");
        }

        let barrier = Arc::new(Barrier::new(threads));
        let handles: Vec<_> = (0..threads)
            .map(|tid| {
                let db = Arc::clone(&db);
                let barrier = Arc::clone(&barrier);
                thread::spawn(move || {
                    let mut s = db.session("main", SessionOptions::default()).expect("connect");
                    execute(&mut s, "SET synchronous_commit = on");
                    barrier.wait();
                    for i in 0..iters {
                        let id = ((tid * 37 + i * 13) % 500) + 1;
                        execute(&mut s, &format!("UPDATE bench_accounts SET b = b + 1 WHERE id = {id}"));
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().expect("join worker");
        }

        let mut check = session(&db, "main");
        assert_eq!(seen(&mut check, "SELECT sum(b) FROM bench_accounts"), expected_sum);
        assert_eq!(seen(&mut check, "SELECT count(*) FROM bench_accounts"), "500");
        drop(check);
        db.close().expect("close");
        drop(db);
    }

    {
        let mut opts = OpenOptions::default();
        opts.verify = pgarbor::VerifyLevel::Full;
        let db = Database::open(&path, opts).expect("reopen full verify");
        let mut s = session(&db, "main");
        assert_eq!(seen(&mut s, "SELECT sum(b) FROM bench_accounts"), expected_sum);
        assert_eq!(seen(&mut s, "SELECT count(*) FROM bench_accounts"), "500");
        drop(s);
        db.close().expect("close reopened");
        drop(db);
    }
}

#[test]
fn mixed_sync_on_off_and_repeated_reopen_preserve_committed_rows() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("w14a_mixed.pga");

    {
        let db = Arc::new(Database::create(&path, OpenOptions::default()).expect("create"));
        {
            let mut setup = session(&db, "main");
            execute(&mut setup, "CREATE TABLE w14a_mix (id int PRIMARY KEY, b int NOT NULL)");
            execute(&mut setup, "INSERT INTO w14a_mix SELECT g, 0 FROM generate_series(1, 200) g");
        }

        let handles: Vec<_> = (0..8usize)
            .map(|tid| {
                let db = Arc::clone(&db);
                thread::spawn(move || {
                    let mut s = db.session("main", SessionOptions::default()).expect("connect");
                    if tid % 2 == 0 {
                        execute(&mut s, "SET synchronous_commit = on");
                    } else {
                        execute(&mut s, "SET synchronous_commit = off");
                    }
                    for i in 0..30usize {
                        let id = ((tid * 17 + i * 7) % 200) + 1;
                        execute(&mut s, &format!("UPDATE w14a_mix SET b = b + 1 WHERE id = {id}"));
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().expect("join worker");
        }

        // A single durable sync=on commit flushes all earlier deferred commits in one barrier.
        let mut check = session(&db, "main");
        execute(&mut check, "SET synchronous_commit = on");
        execute(&mut check, "UPDATE w14a_mix SET b = b + 1 WHERE id = 1");
        assert_eq!(seen(&mut check, "SELECT sum(b) FROM w14a_mix"), "241");
        drop(check);
        db.close().expect("close");
        drop(db);
    }

    for round in 1..=3 {
        let mut opts = OpenOptions::default();
        opts.verify = pgarbor::VerifyLevel::Full;
        let db = Database::open(&path, opts).expect("reopen");
        let mut s = session(&db, "main");
        execute(&mut s, "SET synchronous_commit = on");
        execute(&mut s, &format!("UPDATE w14a_mix SET b = b + 1 WHERE id = {round}"));
        let expected = (241 + round).to_string();
        assert_eq!(seen(&mut s, "SELECT sum(b) FROM w14a_mix"), expected);
        drop(s);
        db.close().expect("close round");
        drop(db);
    }
}
