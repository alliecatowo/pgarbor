//! A statement that has written rows is not started again when the catalog changes under it
//! (PostgreSQL locks its tables before it runs, so it writes every row once).
use std::time::{Duration, Instant};

use pgarbor::Database;

use crate::support::{execute, seen, session};

#[test]
fn a_catalog_change_between_two_writes_of_a_statement_repeats_neither() {
    let db = Database::in_memory().unwrap();
    let (mut gate, mut other) = (session(&db, "main"), session(&db, "main"));
    execute(&mut other, "CREATE TABLE a(x int)");
    execute(&mut other, "CREATE TABLE b(x int)");
    execute(&mut gate, "SELECT pg_advisory_lock(1)");
    std::thread::scope(|scope| {
        let written = scope.spawn(|| {
            let mut writer = session(&db, "main");
            // The first row of a is written, then the second waits, and b is locked only afterwards.
            execute(
                &mut writer,
                "WITH w AS (INSERT INTO b VALUES (1)) INSERT INTO a \
                 SELECT CASE WHEN g = 2 THEN length(pg_advisory_xact_lock(1)::text) ELSE 7 END \
                 FROM generate_series(1, 2) g",
            );
        });
        let start = Instant::now();
        while seen(&mut gate, "SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' AND NOT granted") != "1" {
            assert!(start.elapsed() < Duration::from_secs(20), "the statement never waited");
            std::thread::sleep(Duration::from_millis(5));
        }
        execute(&mut other, "CREATE TABLE unrelated(x int)");
        execute(&mut gate, "SELECT pg_advisory_unlock(1)");
        written.join().unwrap();
    });
    assert_eq!(seen(&mut other, "SELECT (SELECT count(*) FROM a), (SELECT count(*) FROM b)"), "2|1");
}
