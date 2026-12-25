//! Wave 12 Lane 12B integration tests:
//! - Concurrent 8-thread PK updates exercising sharded `StatsStore`, `ServerStats`,
//!   `StorageChanges`, `IdAllocator`, and `NotifyHub` fast paths.
//! - Reopen persistence of updated rows and slot counters (`Database::create`, explicit close/drop).
//! - `REPEATABLE READ` + concurrent `TRUNCATE` visibility through sharded `StorageChanges`.
//! - `LISTEN` / `NOTIFY` commit/abort/unlisten lifecycle across `NotifyHub` atomic guards.

use crate::support::{execute, seen, session};
use pgarbor::{Database, OpenOptions, SessionOptions};
use std::sync::Arc;
use std::thread;

#[test]
fn concurrent_updates_keep_stats_and_sums_exact() {
    let db = Arc::new(Database::in_memory().expect("db"));
    {
        let mut setup = session(&db, "main");
        execute(&mut setup, "CREATE TABLE w12b_acc (id int PRIMARY KEY, b int NOT NULL)");
        execute(&mut setup, "INSERT INTO w12b_acc SELECT g, 0 FROM generate_series(1, 200) g");
    }

    let handles: Vec<_> = (0..8usize)
        .map(|tid| {
            let db = Arc::clone(&db);
            thread::spawn(move || {
                let mut s = db
                    .session("main", SessionOptions::default())
                    .expect("connect");
                for i in 0..40usize {
                    let id = (tid * 20 + (i % 20)) + 1;
                    execute(&mut s, &format!("UPDATE w12b_acc SET b = b + 1 WHERE id = {id}"));
                }
            })
        })
        .collect();
    for h in handles {
        h.join().expect("join worker");
    }

    let mut check = session(&db, "main");
    assert_eq!(seen(&mut check, "SELECT sum(b) FROM w12b_acc"), "320");
    assert_eq!(
        seen(&mut check, "SELECT n_tup_upd FROM pg_stat_user_tables WHERE relname = 'w12b_acc'"),
        "320"
    );
    let commits: i64 = seen(
        &mut check,
        "SELECT xact_commit FROM pg_stat_database WHERE datname = current_database()",
    )
    .parse()
    .expect("xact_commit");
    assert!(commits >= 320, "expected >= 320 commits, got {commits}");
    let tup_upd: i64 = seen(
        &mut check,
        "SELECT tup_updated FROM pg_stat_database WHERE datname = current_database()",
    )
    .parse()
    .expect("tup_updated");
    assert_eq!(tup_upd, 320);

    // Concurrent delete + drop path folds sharded stats cleanly.
    execute(&mut check, "DELETE FROM w12b_acc WHERE id <= 50");
    assert_eq!(
        seen(&mut check, "SELECT n_live_tup FROM pg_stat_user_tables WHERE relname = 'w12b_acc'"),
        "150"
    );
    execute(&mut check, "DROP TABLE w12b_acc");
    assert_eq!(
        seen(&mut check, "SELECT count(*) FROM pg_stat_user_tables WHERE relname = 'w12b_acc'"),
        "0"
    );
}

#[test]
fn sharded_storage_changes_preserves_repeatable_read_truncate() {
    let db = Database::in_memory().expect("db");
    let mut s1 = session(&db, "main");
    let mut s2 = session(&db, "main");
    execute(&mut s1, "CREATE TABLE w12b_rr (id int PRIMARY KEY, v int)");
    execute(&mut s1, "INSERT INTO w12b_rr VALUES (1, 10), (2, 20)");

    execute(&mut s1, "BEGIN ISOLATION LEVEL REPEATABLE READ");
    assert_eq!(seen(&mut s1, "SELECT count(*) FROM w12b_rr"), "2");

    // PG sees the table as empty for an older repeatable-read snapshot after TRUNCATE commits.
    execute(&mut s2, "TRUNCATE w12b_rr");
    assert_eq!(seen(&mut s1, "SELECT count(*) FROM w12b_rr"), "0");
    execute(&mut s1, "COMMIT");

    execute(&mut s2, "INSERT INTO w12b_rr VALUES (3, 30)");
    assert_eq!(seen(&mut s1, "SELECT sum(v) FROM w12b_rr"), "30");
}

#[test]
fn notify_fast_path_roundtrip_and_unlisten() {
    let db = Database::in_memory().expect("db");
    let mut listener = session(&db, "main");
    let mut sender = session(&db, "main");

    // No listeners: NOTIFY commits cleanly without creating pending notifications.
    execute(&mut sender, "NOTIFY w12b_ch, 'ignored'");
    assert!(listener.take_notifications().is_empty());

    execute(&mut listener, "LISTEN w12b_ch");
    assert_eq!(seen(&mut listener, "SELECT pg_listening_channels()"), "w12b_ch");

    execute(&mut sender, "BEGIN");
    execute(&mut sender, "NOTIFY w12b_ch, 'aborted'");
    execute(&mut sender, "ROLLBACK");
    assert!(listener.take_notifications().is_empty());

    execute(&mut sender, "NOTIFY w12b_ch, 'hello'");
    let got = listener.take_notifications();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].channel, "w12b_ch");
    assert_eq!(got[0].payload, "hello");
    assert!(listener.take_notifications().is_empty());

    execute(&mut listener, "UNLISTEN *");
    execute(&mut sender, "NOTIFY w12b_ch, 'after_unlisten'");
    assert!(listener.take_notifications().is_empty());
}

#[test]
fn updated_rows_and_slot_counters_survive_reopen() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("w12b.pgarbor");
    {
        let db = Database::create(&path, OpenOptions::default()).expect("create");
        let mut s = session(&db, "main");
        execute(&mut s, "CREATE TABLE w12b_dur (id int PRIMARY KEY, b int NOT NULL)");
        execute(&mut s, "INSERT INTO w12b_dur SELECT g, 1 FROM generate_series(1, 100) g");
        for id in 1..=100 {
            execute(&mut s, &format!("UPDATE w12b_dur SET b = b + 2 WHERE id = {id}"));
        }
        assert_eq!(seen(&mut s, "SELECT sum(b) FROM w12b_dur"), "300");
        drop(s);
        db.close().expect("close");
        drop(db);
    }
    {
        let db = Database::open(&path, OpenOptions::default()).expect("reopen");
        let mut s = session(&db, "main");
        assert_eq!(seen(&mut s, "SELECT sum(b) FROM w12b_dur"), "300");
        execute(&mut s, "INSERT INTO w12b_dur VALUES (101, 5)");
        execute(&mut s, "UPDATE w12b_dur SET b = b + 5 WHERE id = 101");
        assert_eq!(seen(&mut s, "SELECT sum(b) FROM w12b_dur"), "310");
        drop(s);
        db.close().expect("close reopened");
        drop(db);
    }
}
