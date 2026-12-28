//! `pg_export_snapshot()`, `SET TRANSACTION SNAPSHOT` and the functions of PostgreSQL's isolation tester.
//! Expectations recorded from PostgreSQL 18.6.
use crate::support::{execute, rows, session};
use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use std::time::{Duration, Instant};

fn export(s: &mut Session) -> String {
    match &rows(s, "SELECT pg_export_snapshot()")[0][0] {
        Datum::Text(id) => id.clone(),
        other => panic!("not an identifier: {other:?}"),
    }
}

fn import_error(s: &mut Session, modes: &str, id: &str) -> (String, String) {
    execute(s, &format!("BEGIN ISOLATION LEVEL {modes}"));
    let e = s.simple_query(&format!("SET TRANSACTION SNAPSHOT '{id}'")).expect_err(modes);
    execute(s, "ROLLBACK");
    (e.sqlstate.code().to_string(), e.message.clone())
}

fn count(s: &mut Session) -> Vec<Vec<Datum>> {
    rows(s, "SELECT count(*), sum(a) FROM t")
}

#[test]
fn an_imported_snapshot_sees_what_the_exporter_sees() {
    let db = Database::in_memory().expect("create");
    let (mut a, mut b) = (session(&db, "main"), session(&db, "main"));
    execute(&mut a, "CREATE TABLE t (a bigint)");
    execute(&mut a, "INSERT INTO t VALUES (1)");
    execute(&mut a, "BEGIN ISOLATION LEVEL REPEATABLE READ");
    let id = export(&mut a);
    // Neither the exporter's own change nor a later commit is part of it.
    execute(&mut a, "UPDATE t SET a = 100");
    execute(&mut b, "INSERT INTO t VALUES (2)");
    execute(&mut b, "BEGIN ISOLATION LEVEL REPEATABLE READ");
    execute(&mut b, &format!("SET TRANSACTION SNAPSHOT '{id}'"));
    assert_eq!(rows(&mut b, "SELECT a FROM t"), [[Datum::Int8(1)]]);
    execute(&mut b, "COMMIT");
    assert_ne!(count(&mut b), count(&mut a));

    execute(&mut a, "SAVEPOINT s");
    let e = a.simple_query("SELECT pg_export_snapshot()").expect_err("subtransaction");
    assert_eq!(e.message, "cannot export a snapshot from a subtransaction");
    execute(&mut a, "ROLLBACK TO s; RELEASE s");
    let refused = |code: &str, message: &str| (code.to_string(), message.to_string());
    assert_eq!(
        import_error(&mut b, "SERIALIZABLE", &id),
        refused("0A000", "a serializable transaction cannot import a snapshot from a non-serializable transaction")
    );
    assert_eq!(
        import_error(&mut b, "READ COMMITTED", &id).1,
        "a snapshot-importing transaction must have isolation level SERIALIZABLE or REPEATABLE READ"
    );
    execute(&mut a, "COMMIT");
    let gone = refused("42704", &format!("snapshot \"{id}\" does not exist"));
    assert_eq!(import_error(&mut b, "REPEATABLE READ", &id), gone);
}

#[test]
fn imported_serializable_snapshots_take_part_in_conflict_checks() {
    let db = Database::in_memory().expect("create");
    let (mut a, mut b) = (session(&db, "main"), session(&db, "main"));
    execute(&mut a, "CREATE TABLE t (id int PRIMARY KEY, v int)");
    execute(&mut a, "INSERT INTO t VALUES (1, 1), (2, 2)");
    execute(&mut a, "BEGIN ISOLATION LEVEL SERIALIZABLE");
    let id = export(&mut a);
    execute(&mut b, "BEGIN ISOLATION LEVEL SERIALIZABLE");
    execute(&mut b, &format!("SET TRANSACTION SNAPSHOT '{id}'"));
    rows(&mut a, "SELECT * FROM t WHERE id = 1");
    rows(&mut b, "SELECT * FROM t WHERE id = 2");
    execute(&mut b, "UPDATE t SET v = 7 WHERE id = 1");
    execute(&mut a, "UPDATE t SET v = 8 WHERE id = 2");
    execute(&mut b, "COMMIT");
    assert_eq!(a.simple_query("COMMIT").expect_err("write skew").sqlstate.code(), "40001");
}

#[test]
fn a_wait_for_a_safe_snapshot_names_its_blockers() {
    let db = Database::in_memory().expect("create");
    let (mut writer, mut watcher) = (session(&db, "main"), session(&db, "main"));
    execute(&mut writer, "CREATE TABLE t (a int)");
    execute(&mut writer, "BEGIN ISOLATION LEVEL SERIALIZABLE");
    execute(&mut writer, "INSERT INTO t VALUES (1)");
    let pid = |s: &mut Session| match rows(s, "SELECT pg_backend_pid()")[0][0] {
        Datum::Int4(pid) => pid,
        ref other => panic!("not a pid: {other:?}"),
    };
    let by = pid(&mut writer);
    let (tell, told) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        let db = &db;
        let reader = scope.spawn(move || {
            let mut reader = session(db, "main");
            tell.send(pid(&mut reader)).expect("main thread");
            execute(&mut reader, "BEGIN ISOLATION LEVEL SERIALIZABLE READ ONLY DEFERRABLE");
            rows(&mut reader, "SELECT count(*) FROM t")
        });
        let waiting = told.recv().expect("reader");
        let blocked = format!(
            "SELECT pg_safe_snapshot_blocking_pids({waiting}) = ARRAY[{by}], \
             pg_isolation_test_session_is_blocked({waiting}, '{{}}')"
        );
        let start = Instant::now();
        let mut shown = false;
        while !shown && start.elapsed() < Duration::from_secs(20) {
            shown = rows(&mut watcher, &blocked) == [[Datum::Bool(true), Datum::Bool(true)]];
            std::thread::sleep(Duration::from_millis(5));
        }
        // Before any assertion: the scope joins the reader, which waits for this transaction.
        execute(&mut writer, "COMMIT");
        reader.join().expect("reader");
        assert!(shown, "the reader never waited");
        assert_eq!(rows(&mut watcher, &blocked), [[Datum::Bool(false), Datum::Bool(false)]]);
    });
}

#[test]
fn a_truncate_after_the_exporter_ended_empties_the_table_for_the_importer() {
    let db = Database::in_memory().expect("create");
    let (mut a, mut b, mut c) = (session(&db, "main"), session(&db, "main"), session(&db, "main"));
    execute(&mut a, "CREATE TABLE t (a bigint)");
    for level in ["REPEATABLE READ", "READ COMMITTED"] {
        execute(&mut a, "INSERT INTO t VALUES (1)");
        execute(&mut a, &format!("BEGIN ISOLATION LEVEL {level}"));
        let id = export(&mut a);
        execute(&mut b, "BEGIN ISOLATION LEVEL REPEATABLE READ");
        execute(&mut b, &format!("SET TRANSACTION SNAPSHOT '{id}'"));
        execute(&mut a, "COMMIT");
        execute(&mut c, "TRUNCATE t");
        assert_eq!(rows(&mut b, "SELECT count(*) FROM t"), [[Datum::Int8(0)]], "{level}");
        execute(&mut b, "COMMIT");
    }
}

#[test]
fn a_concurrent_refresh_stays_hidden_after_a_frozen_one() {
    let db = Database::in_memory().expect("create");
    let (mut a, mut b) = (session(&db, "main"), session(&db, "main"));
    execute(&mut a, "CREATE TABLE s (x int PRIMARY KEY); INSERT INTO s VALUES (1)");
    execute(&mut a, "CREATE MATERIALIZED VIEW m AS SELECT x FROM s; CREATE UNIQUE INDEX ON m (x)");
    execute(&mut a, "BEGIN ISOLATION LEVEL REPEATABLE READ");
    rows(&mut a, "SELECT 1");
    execute(&mut b, "INSERT INTO s VALUES (2)");
    execute(&mut b, "REFRESH MATERIALIZED VIEW m");
    execute(&mut b, "INSERT INTO s VALUES (3)");
    execute(&mut b, "REFRESH MATERIALIZED VIEW CONCURRENTLY m");
    assert_eq!(rows(&mut a, "SELECT x FROM m ORDER BY x"), [[Datum::Int4(1)], [Datum::Int4(2)]]);
    assert!(rows(&mut a, "SELECT x FROM m WHERE x = 3").is_empty());
    execute(&mut a, "COMMIT");
}
