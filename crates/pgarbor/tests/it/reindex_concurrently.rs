//! REINDEX CONCURRENTLY builds a copy of an index that then takes its place. Expected results are
//! PostgreSQL 18.6's.

use crate::support;

use std::time::{Duration, Instant};

use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn text(s: &mut Session, sql: &str) -> Vec<String> {
    let cell = |d: &Datum| match d {
        Datum::Text(t) => t.to_string(),
        other => panic!("not text: {other:?}"),
    };
    rows(s, sql).iter().map(|r| r.iter().map(cell).collect::<Vec<_>>().join(" ")).collect()
}

fn indexes(s: &mut Session, table: &str) -> Vec<String> {
    let sql = format!(
        "SELECT relname || ' ' || indisprimary || ' ' || indisvalid FROM pg_index JOIN pg_class ON oid = indexrelid \
         WHERE indrelid = '{table}'::regclass ORDER BY relname"
    );
    text(s, &sql)
}

#[test]
fn the_copy_takes_over_constraint_comment_and_name() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE r (a int PRIMARY KEY, b int)");
    execute(&mut s, "CREATE UNIQUE INDEX r_b ON r (b)");
    execute(&mut s, "CREATE TABLE rf (a int REFERENCES r)");
    execute(&mut s, "COMMENT ON INDEX r_pkey IS 'key'");
    execute(&mut s, "INSERT INTO r VALUES (1, 1), (2, 2)");
    let oid = "SELECT 'r_pkey'::regclass::oid::text";
    let before = text(&mut s, oid);
    execute(&mut s, "REINDEX TABLE CONCURRENTLY r");
    assert_ne!(text(&mut s, oid), before);
    assert_eq!(indexes(&mut s, "r"), ["r_b false true", "r_pkey true true"]);
    let users = "SELECT conname || ' ' || conindid::regclass FROM pg_constraint \
                 WHERE conrelid IN ('r'::regclass, 'rf'::regclass) AND contype IN ('p', 'f') ORDER BY conname";
    assert_eq!(text(&mut s, users), ["r_pkey r_pkey", "rf_a_fkey r_pkey"]);
    assert_eq!(text(&mut s, "SELECT obj_description('r_pkey'::regclass, 'pg_class')"), ["key"]);
    let e = s.simple_query("INSERT INTO rf VALUES (3)").expect_err("no such key");
    assert_eq!(e.message, "insert or update on table \"rf\" violates foreign key constraint \"rf_a_fkey\"");
    let e = s.simple_query("INSERT INTO r VALUES (1, 3)").expect_err("duplicate");
    assert_eq!(e.message, "duplicate key value violates unique constraint \"r_pkey\"");
    execute(&mut s, "SET enable_seqscan = off");
    assert_eq!(rows(&mut s, "SELECT b FROM r WHERE a = 2"), [[Datum::Int4(2)]]);
}

#[test]
fn a_failed_rebuild_leaves_every_copy_behind() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE x (a int, b int)");
    execute(&mut s, "INSERT INTO x VALUES (1, 1), (1, 2)");
    s.simple_query("CREATE UNIQUE INDEX CONCURRENTLY x_a ON x (a)").expect_err("duplicate");
    for copy in ["x_a_ccnew", "x_a_ccnew1"] {
        let e = s.simple_query("REINDEX INDEX CONCURRENTLY x_a").expect_err("duplicate");
        assert_eq!(e.message, format!("could not create unique index \"{copy}\""));
    }
    assert_eq!(indexes(&mut s, "x"), ["x_a false false", "x_a_ccnew false false", "x_a_ccnew1 false false"]);
    assert_eq!(rows(&mut s, "SELECT pg_relation_size('x_a')"), [[Datum::Int8(0)]]);
    // Invalid indexes are not maintained, and the table is still usable.
    execute(&mut s, "DELETE FROM x WHERE b = 2");
    execute(&mut s, "REINDEX TABLE CONCURRENTLY x");
    assert_eq!(indexes(&mut s, "x")[0], "x_a false false");
    execute(&mut s, "REINDEX INDEX CONCURRENTLY x_a");
    assert_eq!(indexes(&mut s, "x")[0], "x_a false true");
}

/// A DROP INDEX that queued for the table while the rebuild waited for a writer must not run between
/// the commit of the invalid copy and the rebuild.
#[test]
fn a_drop_of_the_original_deadlocks_and_the_rebuild_goes_on() {
    let db = Database::in_memory().expect("create");
    let mut writer = session(&db, "main");
    let mut watcher = session(&db, "main");
    execute(&mut writer, "CREATE TABLE y (a int)");
    execute(&mut writer, "CREATE INDEX y_a ON y (a)");
    execute(&mut writer, "BEGIN");
    execute(&mut writer, "INSERT INTO y VALUES (1)");
    // Does not panic: the scope below joins threads that wait for the writer, which must commit first.
    let mut until_waiting = |n: i64| {
        let start = Instant::now();
        while rows(&mut watcher, "SELECT count(*) FROM pg_locks WHERE NOT granted") != [[Datum::Int8(n)]] {
            if start.elapsed() >= Duration::from_secs(20) {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        true
    };
    std::thread::scope(|scope| {
        // Which waiter finds the cycle is decided by the deadlock timers, not by how long the rebuild takes. The drop
        // checks first, when its wait is older than the rebuild's second wait: the rebuild starts that wait only after
        // the writer commits and the copy is built. The rebuild's own check comes much later, and only as a fallback.
        let run = |sql: &'static str, deadlock_timeout: &'static str| {
            let db = &db;
            scope.spawn(move || {
                let mut s = session(db, "main");
                execute(&mut s, &format!("SET deadlock_timeout = '{deadlock_timeout}'"));
                s.simple_query(sql).map(|_| ()).map_err(|e| e.message.clone())
            })
        };
        let reindex = run("REINDEX INDEX CONCURRENTLY y_a", "10s");
        let reindex_waited = until_waiting(1);
        let drop = run("DROP INDEX y_a", "3s");
        let drop_waited = reindex_waited && until_waiting(2);
        // The rebuild waits for the drop once the writer is gone. By then the drop has waited long enough that a late
        // wake-up does not turn the order of the two deadlock checks around.
        let longest = "SELECT max(clock_timestamp() - waitstart) > interval '300 ms' FROM pg_locks WHERE mode = 'AccessExclusiveLock' AND NOT granted";
        let start = Instant::now();
        let mut drop_aged = false;
        while drop_waited && !drop_aged && start.elapsed() < Duration::from_secs(20) {
            drop_aged = rows(&mut writer, longest) == [[Datum::Bool(true)]];
            std::thread::sleep(Duration::from_millis(5));
        }
        execute(&mut writer, "COMMIT");
        assert!(reindex_waited, "REINDEX did not wait for the writer");
        assert!(drop_waited, "DROP INDEX did not wait behind REINDEX");
        assert!(drop_aged, "the drop does not wait");
        assert_eq!(reindex.join().expect("reindex thread"), Ok(()));
        // The rebuild then waits for the snapshot of the drop, which waits for the rebuild's lock. PG 18.6 ends the
        // drop, whose wait is the older one.
        assert_eq!(drop.join().expect("drop thread"), Err("deadlock detected".into()));
    });
    assert_eq!(indexes(&mut writer, "y").len(), 1);
    // The session locks of the rebuild are gone.
    let held = "SELECT count(*) FROM pg_locks WHERE relation = 'y'::regclass";
    assert_eq!(rows(&mut writer, held), [[Datum::Int8(0)]]);
}
