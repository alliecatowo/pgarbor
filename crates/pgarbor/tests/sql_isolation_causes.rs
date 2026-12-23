//! Behavior PostgreSQL 18.6's isolation specs rely on.
use pgarbor::{Database, Session, SessionOptions};
use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

fn session(db: &Database) -> Session {
    db.session("main", SessionOptions::default()).expect("session")
}

fn run(s: &mut Session, sql: &str) -> Option<String> {
    s.simple_query(sql).err().map(|e| e.message)
}

/// `insert-conflict-specconflict`, `deadlock` specs: a notice raised before a lock wait is delivered
/// before the wait.
#[test]
fn notices_are_delivered_before_a_lock_wait() {
    let db = Database::in_memory().expect("database");
    let mut holder = session(&db);
    let mut waiter = session(&db);
    assert_eq!(run(&mut holder, "SELECT pg_advisory_lock(1)"), None);
    let seen = Rc::new(RefCell::new(Vec::new()));
    let sink = seen.clone();
    waiter.set_notice_sink(Some(Rc::new(move |notices: Vec<pgarbor::PgError>| {
        sink.borrow_mut().extend(notices.into_iter().map(|n| n.message));
    })));
    let got = run(
        &mut waiter,
        "SET lock_timeout = 100; DO $$ BEGIN RAISE NOTICE 'waiting'; PERFORM pg_advisory_lock(1); END $$",
    );
    assert_eq!(got.as_deref(), Some("canceling statement due to lock timeout"));
    assert_eq!(*seen.borrow(), ["waiting"]);
}

/// `eval-plan-qual` `delwctefail`: the row one part of a query wrote and a function then wrote again.
#[test]
fn a_row_written_again_by_a_nested_command_cannot_be_deleted() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db);
    let setup = "CREATE TABLE a(id int, v int); INSERT INTO a VALUES (1, 0); \
        CREATE FUNCTION bump() RETURNS int LANGUAGE sql AS 'UPDATE a SET v = v + 1 WHERE id = 1 RETURNING v'";
    assert_eq!(run(&mut s, setup), None);
    let got = run(
        &mut s,
        "WITH u AS (UPDATE a SET v = 10 WHERE id = 1 RETURNING id, bump()) DELETE FROM a USING u WHERE a.id = u.id",
    );
    assert_eq!(
        got.as_deref(),
        Some("tuple to be deleted was already modified by an operation triggered by the current command")
    );
}

/// `fk-partitioned-2`: a transaction snapshot's FK check locks the partition row it sees.
#[test]
fn a_repeatable_read_fk_check_keeps_the_referenced_partition_row() {
    let db = Database::in_memory().expect("database");
    let mut a = session(&db);
    let setup = "CREATE TABLE p(a int PRIMARY KEY) PARTITION BY LIST (a); \
        CREATE TABLE p1 PARTITION OF p FOR VALUES IN (1); INSERT INTO p VALUES (1); \
        CREATE TABLE f(a int REFERENCES p)";
    assert_eq!(run(&mut a, setup), None);
    assert_eq!(run(&mut a, "BEGIN ISOLATION LEVEL REPEATABLE READ; INSERT INTO f VALUES (1)"), None);
    let db = std::sync::Arc::new(db);
    let theirs = db.clone();
    let deleter = std::thread::spawn(move || {
        let mut b = session(&theirs);
        run(&mut b, "SET lock_timeout = 100; DELETE FROM p WHERE a = 1")
    });
    assert_eq!(deleter.join().expect("deleter").as_deref(), Some("canceling statement due to lock timeout"));
    std::thread::sleep(Duration::from_millis(1));
    assert_eq!(run(&mut a, "COMMIT"), None);
}

/// `temp-schema-cleanup`: a session that terminates itself stops at once and drops its temporary table.
#[test]
fn a_session_terminating_itself_removes_its_temporary_objects() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db);
    assert_eq!(run(&mut s, "CREATE TEMP TABLE scratch(a int)"), None);
    let got = run(&mut s, "SELECT pg_terminate_backend(pg_backend_pid())");
    assert_eq!(got.as_deref(), Some("terminating connection due to administrator command"));
    drop(s);
    let mut other = session(&db);
    assert_eq!(run(&mut other, "DO $$ BEGIN IF EXISTS (SELECT 1 FROM pg_class WHERE relname = 'scratch') THEN RAISE 'left behind'; END IF; END $$"), None);
}

/// EvalPlanQual of a join: an UPDATE ... FROM and a DELETE ... USING that waited apply to the latest version.
#[test]
fn a_join_writer_runs_again_over_the_latest_row_version() {
    let db = std::sync::Arc::new(Database::in_memory().expect("database"));
    let mut a = session(&db);
    let setup = "CREATE TABLE t(k int PRIMARY KEY, v int); INSERT INTO t VALUES (1, 1), (2, 2); \
        CREATE TABLE u(k int); INSERT INTO u VALUES (1), (2)";
    assert_eq!(run(&mut a, setup), None);
    let writes = [
        "UPDATE t SET v = v * 10 FROM u WHERE t.k = u.k AND t.v < 3",
        "DELETE FROM t USING u WHERE t.k = u.k AND t.v >= 20",
    ];
    for write in writes {
        assert_eq!(run(&mut a, "BEGIN; UPDATE t SET v = v + 1"), None);
        let theirs = db.clone();
        let waiter = std::thread::spawn(move || run(&mut session(&theirs), write));
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(run(&mut a, "COMMIT"), None);
        assert_eq!(waiter.join().expect("waiter"), None, "{write}");
    }
    // 1: 2, then 20, then 21 and deleted. 2: 3 no longer met `v < 3`, then 4.
    let gone = "DO $$ BEGIN IF (SELECT string_agg(k || ':' || v, ',' ORDER BY k) FROM t) <> '2:4' \
        THEN RAISE 'wrong rows'; END IF; END $$";
    assert_eq!(run(&mut a, gone), None);
}
