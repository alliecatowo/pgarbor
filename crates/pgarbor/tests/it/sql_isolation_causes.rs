//! Behavior PostgreSQL 18.6's isolation specs rely on.
use pgarbor::{Database, Session, SessionOptions};
use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

fn session(db: &Database) -> Session {
    db.session("main", SessionOptions::default()).expect("session")
}

fn run(s: &mut Session, sql: &str) -> Option<String> {
    s.simple_query(sql).err().map(|e| e.message.clone())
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
        sink.borrow_mut().extend(notices.into_iter().map(|n| n.message.clone()));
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

/// An update of a partition's row that keeps its keys does not block `FOR KEY SHARE`; a move to another partition does.
#[test]
fn a_partition_row_update_takes_the_weaker_lock_unless_it_moves_the_row() {
    let db = std::sync::Arc::new(Database::in_memory().expect("database"));
    let mut a = session(&db);
    let setup = "CREATE TABLE p(k int, v int, w int) PARTITION BY RANGE (v); \
        CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (10); \
        CREATE TABLE p2 PARTITION OF p FOR VALUES FROM (10) TO (20); INSERT INTO p VALUES (1, 1, 1)";
    assert_eq!(run(&mut a, setup), None);
    let lock = "SET lock_timeout = 100; SELECT * FROM p FOR KEY SHARE";
    let mut b = session(&db);
    assert_eq!(run(&mut a, "BEGIN; UPDATE p SET w = 2"), None);
    assert_eq!(run(&mut b, lock), None);
    assert_eq!(run(&mut a, "UPDATE p SET v = 11"), None);
    assert_eq!(run(&mut b, lock).as_deref(), Some("canceling statement due to lock timeout"));
    assert_eq!(run(&mut a, "ROLLBACK"), None);
}

#[test]
fn replacing_a_view_waits_for_its_readers() {
    let db = Database::in_memory().expect("database");
    let (mut a, mut b) = (session(&db), session(&db));
    assert_eq!(run(&mut a, "CREATE VIEW v AS SELECT 1 AS a; BEGIN; SELECT * FROM v"), None);
    let got = run(&mut b, "SET lock_timeout = 100; CREATE OR REPLACE VIEW v AS SELECT 2 AS a");
    assert_eq!(got.as_deref(), Some("canceling statement due to lock timeout"));
}

#[test]
fn each_execution_of_a_prepared_statement_locks_its_views() {
    let db = Database::in_memory().expect("database");
    let (mut a, mut b) = (session(&db), session(&db));
    let setup = "CREATE VIEW v AS SELECT 1 AS a; CREATE VIEW w AS SELECT * FROM v; PREPARE p AS SELECT * FROM w";
    assert_eq!(run(&mut a, setup), None);
    assert_eq!(run(&mut a, "BEGIN; EXECUTE p"), None);
    let got = run(&mut b, "SET lock_timeout = 100; BEGIN; LOCK TABLE v");
    assert_eq!(got.as_deref(), Some("canceling statement due to lock timeout"));
}

/// `intra-grant-inplace`: a row lock on `pg_class` holds off GRANT, but FOR KEY SHARE does not.
#[test]
fn a_row_lock_on_pg_class_holds_off_grant() {
    let db = Database::in_memory().expect("database");
    let mut locker = session(&db);
    let mut writer = session(&db);
    assert_eq!(run(&mut locker, "CREATE TABLE t(c int)"), None);
    let lock = "BEGIN; SELECT relhasindex FROM pg_class WHERE oid = 't'::regclass FOR";
    let grant = "SET lock_timeout = 100; BEGIN; GRANT SELECT ON t TO PUBLIC; ROLLBACK";
    assert_eq!(run(&mut locker, &format!("{lock} KEY SHARE")), None);
    assert_eq!(run(&mut writer, grant), None);
    assert_eq!(run(&mut locker, "COMMIT"), None);
    assert_eq!(run(&mut locker, &format!("{lock} NO KEY UPDATE")), None);
    assert_eq!(run(&mut writer, grant).as_deref(), Some("canceling statement due to lock timeout"));
}

/// `reindex-concurrently-toast`: TOAST relations can be renamed under `allow_system_table_mods`.
#[test]
fn a_toast_table_can_be_renamed_and_reindexed() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db);
    let setup = "CREATE TABLE w(id int PRIMARY KEY, data text); SET allow_system_table_mods = on; \
        DO $$ DECLARE t text; BEGIN SELECT reltoastrelid::regclass::text INTO t FROM pg_class WHERE relname = 'w'; \
        EXECUTE 'ALTER TABLE ' || t || ' RENAME TO w_toast'; END $$";
    assert_eq!(run(&mut s, setup), None);
    assert_eq!(run(&mut s, "REINDEX TABLE CONCURRENTLY pg_toast.w_toast"), None);
}
