//! What a transaction with an older snapshot sees of later commits. Expected results are PostgreSQL 18.6's.

use crate::support;

use std::time::{Duration, Instant};

use pgarbor::{Database, Session};
use pgarbor_common::SqlState;
use pgarbor_types::Datum;
use support::{execute, rows, session};

const RR: &str = "BEGIN ISOLATION LEVEL REPEATABLE READ";

fn text(s: &mut Session, sql: &str) -> Vec<String> {
    let cell = |d: &Datum| match d {
        Datum::Text(t) => t.to_string(),
        other => panic!("not text: {other:?}"),
    };
    rows(s, sql).iter().map(|r| r.iter().map(cell).collect::<Vec<_>>().join(" ")).collect()
}

/// Wait until some session waits for a lock. False after a while, so that the caller can end the others.
fn someone_waits(s: &mut Session) -> bool {
    let start = Instant::now();
    while rows(s, "SELECT count(*) FROM pg_locks WHERE NOT granted") == [[Datum::Int8(0)]] {
        if start.elapsed() >= Duration::from_secs(20) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    true
}

/// Runs `truncate` on a session that holds advisory lock 1 while an exporter waits for that lock, then
/// hands the exported snapshot to `import` while the exporter is still open. The lock holder is owned by
/// the scope closure, so a panic in it releases the lock before the exporter is joined.
fn export_while_truncating(db: &Database, truncate: &str, import: impl FnOnce(&Database, &str)) {
    let mut other = session(db, "main");
    let mut watcher = session(db, "main");
    execute(&mut other, "CREATE TABLE IF NOT EXISTS t (a int)");
    execute(&mut other, "INSERT INTO t VALUES (1)");
    execute(&mut other, "SELECT pg_advisory_lock(1)");
    let (exported, id) = std::sync::mpsc::channel();
    let (done, finish) = std::sync::mpsc::channel::<()>();
    std::thread::scope(|scope| {
        let mut other = other;
        let done = done;
        // The exporting transaction stays open until the importer is done, or until `done` is dropped.
        scope.spawn(move || {
            let mut exporter = session(db, "main");
            execute(&mut exporter, "BEGIN");
            let id = text(&mut exporter, "SELECT pg_export_snapshot() FROM (SELECT pg_advisory_xact_lock(1)) l").remove(0);
            exported.send(id).expect("send");
            let _ = finish.recv_timeout(Duration::from_secs(60));
        });
        let waited = someone_waits(&mut watcher);
        // The statement has its snapshot and has not exported it yet.
        execute(&mut other, truncate);
        execute(&mut other, "SELECT pg_advisory_unlock(1)");
        assert!(waited, "the export did not wait");
        let id = id.recv_timeout(Duration::from_secs(20)).expect("exported");
        import(db, &id);
        done.send(()).expect("send");
    });
}

#[test]
fn a_statement_snapshot_exported_after_a_truncate_shows_it() {
    let db = Database::in_memory().expect("create");
    export_while_truncating(&db, "TRUNCATE t", |db, id| {
        let mut importer = session(db, "main");
        execute(&mut importer, RR);
        execute(&mut importer, &format!("SET TRANSACTION SNAPSHOT '{id}'"));
        assert_eq!(rows(&mut importer, "SELECT count(*) FROM t"), [[Datum::Int8(0)]]);
    });
}

/// A failed TRUNCATE used to leave the lock held while the exporter was joined: the test hung instead of failing.
#[test]
fn a_failed_truncate_while_an_export_waits_fails_the_test_without_hanging() {
    let db = Database::in_memory().expect("create");
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        export_while_truncating(&db, "TRUNCATE missing", |_, _| panic!("the import must not run"));
    }));
    let message = outcome.expect_err("the failed TRUNCATE is reported");
    let message = message.downcast_ref::<String>().cloned().unwrap_or_default();
    assert!(message.contains("SQL \"TRUNCATE missing\" failed") && message.contains("does not exist"), "{message}");
}

#[test]
fn an_imported_snapshot_keeps_knowing_the_rows_that_were_rekeyed() {
    let db = Database::in_memory().expect("create");
    let mut writer = session(&db, "main");
    let mut exporter = session(&db, "main");
    let mut importer = session(&db, "main");
    execute(&mut writer, "CREATE TABLE p (id int PRIMARY KEY, v int)");
    execute(&mut writer, "INSERT INTO p VALUES (1, 0)");
    execute(&mut exporter, RR);
    let id = text(&mut exporter, "SELECT pg_export_snapshot()").remove(0);
    execute(&mut writer, "UPDATE p SET id = 2");
    execute(&mut importer, RR);
    execute(&mut importer, &format!("SET TRANSACTION SNAPSHOT '{id}'"));
    execute(&mut exporter, "COMMIT");
    // Another commit, which forgets what no transaction needs.
    execute(&mut writer, "UPDATE p SET v = v");
    let error = importer.simple_query("SELECT * FROM p FOR KEY SHARE").expect_err("rekeyed");
    assert_eq!(error.sqlstate, SqlState::SERIALIZATION_FAILURE);
}

#[test]
fn a_privilege_revoked_while_lock_table_waits_is_refused() {
    let db = Database::in_memory().expect("create");
    let mut owner = session(&db, "main");
    let mut watcher = session(&db, "main");
    execute(&mut owner, "CREATE TABLE t (a int)");
    execute(&mut owner, "CREATE ROLE r");
    execute(&mut owner, "GRANT SELECT ON t TO r");
    execute(&mut owner, "BEGIN");
    execute(&mut owner, "LOCK TABLE t");
    execute(&mut owner, "REVOKE SELECT ON t FROM r");
    std::thread::scope(|scope| {
        let db = &db;
        let lock = scope.spawn(move || {
            let mut reader = session(db, "main");
            execute(&mut reader, "SET ROLE r");
            execute(&mut reader, "BEGIN");
            reader.simple_query("LOCK TABLE t IN ACCESS SHARE MODE").map(|_| ()).map_err(|e| (e.sqlstate, e.message.clone()))
        });
        let waited = someone_waits(&mut watcher);
        execute(&mut owner, "COMMIT");
        assert!(waited, "LOCK TABLE did not wait");
        let error = lock.join().expect("lock thread").expect_err("revoked");
        assert_eq!(error, (SqlState::INSUFFICIENT_PRIVILEGE, "permission denied for table t".into()));
    });
}

#[test]
fn rows_written_after_an_enum_rename_keep_their_labels() {
    let db = Database::in_memory().expect("create");
    let mut old = session(&db, "main");
    let mut other = session(&db, "main");
    execute(&mut other, "CREATE TYPE e AS ENUM ('a', 'b')");
    execute(&mut other, "CREATE TABLE en (v e)");
    execute(&mut other, "INSERT INTO en VALUES ('a'), ('b')");
    execute(&mut old, RR);
    execute(&mut old, "SELECT * FROM en");
    execute(&mut other, "ALTER TYPE e RENAME VALUE 'a' TO 'c'");
    execute(&mut other, "ALTER TYPE e RENAME VALUE 'b' TO 'a'");
    execute(&mut old, "INSERT INTO en VALUES ('a')");
    assert_eq!(text(&mut old, "SELECT v::text AS t FROM en ORDER BY en.v"), ["c", "a", "a"]);
}

#[test]
fn a_concurrent_refresh_after_a_plain_one_adds_nothing_to_older_snapshots() {
    let db = Database::in_memory().expect("create");
    let mut old = session(&db, "main");
    let mut other = session(&db, "main");
    execute(&mut other, "CREATE TABLE src (i int)");
    execute(&mut other, "INSERT INTO src VALUES (1)");
    execute(&mut other, "CREATE MATERIALIZED VIEW m AS SELECT i FROM src");
    execute(&mut other, "CREATE UNIQUE INDEX m_i ON m (i)");
    execute(&mut old, RR);
    execute(&mut old, "SELECT 1");
    execute(&mut other, "BEGIN");
    execute(&mut other, "REFRESH MATERIALIZED VIEW m");
    execute(&mut other, "INSERT INTO src VALUES (2)");
    execute(&mut other, "DELETE FROM src WHERE i = 1");
    execute(&mut other, "SAVEPOINT s");
    execute(&mut other, "REFRESH MATERIALIZED VIEW CONCURRENTLY m");
    execute(&mut other, "COMMIT");
    assert_eq!(rows(&mut old, "SELECT i FROM m"), [[Datum::Int4(1)]]);
    assert_eq!(rows(&mut old, "SELECT i FROM m WHERE i > 0"), [[Datum::Int4(1)]]);
    execute(&mut old, "COMMIT");
    assert_eq!(rows(&mut old, "SELECT i FROM m"), [[Datum::Int4(2)]]);
}

#[test]
fn a_deferred_key_freed_before_the_check_is_no_duplicate() {
    let db = Database::in_memory().expect("create");
    let mut old = session(&db, "main");
    let mut other = session(&db, "main");
    execute(&mut other, "CREATE TABLE u (k int UNIQUE DEFERRABLE INITIALLY DEFERRED)");
    execute(&mut other, "INSERT INTO u VALUES (1)");
    execute(&mut old, RR);
    execute(&mut old, "SELECT * FROM u");
    execute(&mut other, "BEGIN");
    execute(&mut other, "DELETE FROM u");
    execute(&mut old, "INSERT INTO u VALUES (1)");
    execute(&mut other, "COMMIT");
    execute(&mut old, "COMMIT");
    assert_eq!(rows(&mut old, "SELECT k FROM u"), [[Datum::Int4(1)]]);
}

#[test]
fn order_by_may_have_several_keys_after_a_variadic_argument() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    // The keys are parsed, and the name is then found to be no aggregate.
    let error = s.simple_query("SELECT concat(VARIADIC ARRAY[1, 2] ORDER BY 1, 2)").expect_err("not an aggregate");
    assert_eq!(error.sqlstate, SqlState::WRONG_OBJECT_TYPE);
    let error = s.simple_query("SELECT concat(VARIADIC ARRAY[1, 2], 3)").expect_err("an argument after VARIADIC");
    assert_eq!(error.sqlstate, SqlState::SYNTAX_ERROR);
}
