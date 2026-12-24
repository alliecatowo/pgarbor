//! Starting and ending a session while others change the catalog. PostgreSQL writes nothing at a
//! plain connect, so it neither waits for a schema change nor fails because of one.

use std::sync::mpsc;
use std::time::{Duration, Instant};

use pgarbor::{Database, OpenOptions, Session};
use pgarbor_types::Datum;

use crate::support::{execute, rows, session};

const LEFT: &str = "SELECT count(*) FROM pg_namespace WHERE nspname LIKE 'pg\\_temp\\_%'";

fn database(max_sessions: usize) -> (tempfile::TempDir, Database) {
    let dir = tempfile::tempdir().expect("temporary directory");
    let options = OpenOptions { max_sessions, ..Default::default() };
    let db = Database::create(dir.path().join("t.pgarbor"), options).expect("new database");
    (dir, db)
}

fn wait_for_waiters(watcher: &mut Session, n: i64) {
    let start = Instant::now();
    while rows(watcher, "SELECT count(*) FROM pg_locks WHERE NOT granted") != [[Datum::Int8(n)]] {
        assert!(start.elapsed() < Duration::from_secs(30), "never saw {n} waiting");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// A branch made while a session has temporary tables starts with them and no session to drop them,
/// as a file does after the process that had it open died.
#[test]
fn connecting_beside_a_schema_change_leaves_a_dead_sessions_objects_for_later() {
    let (_dir, db) = database(4);
    let mut ending = session(&db, "main");
    execute(&mut ending, "CREATE TEMP TABLE left_behind (a int)");
    db.create_branch("copy", "main").expect("branch");
    let mut holder = session(&db, "copy");
    drop(ending);
    let mut watcher = session(&db, "copy");
    assert_eq!(rows(&mut watcher, LEFT), [[Datum::Int8(1)]]);
    execute(&mut holder, "BEGIN");
    execute(&mut holder, "CREATE VIEW held AS SELECT 1");

    let (done, connected) = mpsc::channel();
    std::thread::scope(|scope| {
        let db = &db;
        scope.spawn(move || {
            // More than there are session numbers, so the left one comes up.
            for _ in 0..8 {
                let mut new = session(db, "copy");
                let seen = rows(&mut new, "SELECT count(*) FROM pg_class WHERE relname = 'left_behind' AND pg_table_is_visible(oid)");
                done.send(seen).expect("the test thread");
            }
        });
        for i in 0..8 {
            let seen = connected.recv_timeout(Duration::from_secs(20));
            if seen.is_err() {
                execute(&mut holder, "ROLLBACK");
            }
            assert_eq!(seen.expect("connect waited for the schema change"), [[Datum::Int8(0)]], "connection {i}");
        }
    });
    execute(&mut holder, "COMMIT");
    // With the lock free, the next session with that number drops them.
    for _ in 0..4 {
        drop(session(&db, "copy"));
    }
    assert_eq!(rows(&mut watcher, LEFT), [[Datum::Int8(0)]]);
}

#[test]
fn a_session_that_ends_keeps_its_turn_at_the_catalog() {
    let (_dir, db) = database(10);
    let mut first = session(&db, "main");
    let mut watcher = session(&db, "main");
    let (created, temp_made) = mpsc::channel();
    let (end, ending) = mpsc::channel::<()>();
    std::thread::scope(|scope| {
        let db = &db;
        scope.spawn(move || {
            let mut temp = session(&db, "main");
            execute(&mut temp, "CREATE TEMP TABLE t (a int)");
            created.send(()).expect("the test thread");
            ending.recv().expect("the test thread");
            drop(temp);
        });
        temp_made.recv().expect("the temporary table");
        execute(&mut first, "BEGIN");
        execute(&mut first, "CREATE VIEW v1 AS SELECT 1");
        end.send(()).expect("the ending session");
        wait_for_waiters(&mut watcher, 1);
        let second = scope.spawn(move || {
            let mut second = session(&db, "main");
            execute(&mut second, "BEGIN");
            execute(&mut second, "CREATE VIEW v2 AS SELECT 2");
            let left = rows(&mut second, LEFT);
            execute(&mut second, "COMMIT");
            left
        });
        wait_for_waiters(&mut watcher, 2);
        execute(&mut first, "COMMIT");
        // The schema change that asked after the ending session comes after its cleanup.
        assert_eq!(second.join().expect("the second change"), [[Datum::Int8(0)]]);
    });
}
