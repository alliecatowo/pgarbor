//! LOCK TABLE takes no transaction snapshot, and locks what its name means once it has the lock.
//! Expectations from PostgreSQL 18.6.
use crate::support::{execute, seen, session, while_waiting};
use pgarbor::Database;

#[test]
fn the_first_query_after_lock_table_takes_the_snapshot() {
    let db = Database::in_memory().unwrap();
    let (mut a, mut b) = (session(&db, "main"), session(&db, "main"));
    execute(&mut a, "CREATE TABLE c(a int)");
    execute(&mut a, "CREATE TABLE t(v int)");
    execute(&mut a, "INSERT INTO t VALUES (10)");
    for level in ["REPEATABLE READ", "SERIALIZABLE"] {
        execute(&mut a, &format!("BEGIN ISOLATION LEVEL {level}"));
        execute(&mut a, "SAVEPOINT s");
        assert_eq!(seen(&mut a, "LOCK TABLE nope"), "42P01 relation \"nope\" does not exist");
        execute(&mut a, "ROLLBACK TO s");
        execute(&mut a, "LOCK TABLE c");
        execute(&mut b, "UPDATE t SET v = v + 5");
        let v = seen(&mut a, "SELECT v FROM t");
        assert_eq!(v, seen(&mut b, "SELECT v FROM t"), "{level}");
        execute(&mut a, "UPDATE t SET v = v + 5");
        execute(&mut a, "COMMIT");
    }
    execute(&mut a, "BEGIN");
    execute(&mut a, "LOCK TABLE c");
    execute(&mut a, "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ");
    execute(&mut a, "ROLLBACK");
    execute(&mut a, "PREPARE q AS SELECT 1");
    for sql in ["DEALLOCATE q", "DISCARD PLANS"] {
        execute(&mut a, "BEGIN");
        execute(&mut a, sql);
        let late = "25001 SET TRANSACTION ISOLATION LEVEL must be called before any query";
        assert_eq!(seen(&mut a, "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ"), late, "{sql}");
        execute(&mut a, "ROLLBACK");
    }
}

#[test]
fn a_lock_that_waited_sees_what_the_holder_committed() {
    let db = Database::in_memory().unwrap();
    let mut holder = session(&db, "main");
    let begin = "BEGIN ISOLATION LEVEL REPEATABLE READ";
    execute(&mut holder, "CREATE TABLE c(a int)");
    execute(&mut holder, "BEGIN");
    execute(&mut holder, "INSERT INTO c VALUES (1)");
    let shown = while_waiting(&db, &[begin, "LOCK TABLE c", "SELECT * FROM c"], || execute(&mut holder, "COMMIT"));
    assert_eq!(shown[1..], ["", "1"]);

    for sql in ["BEGIN", "ALTER TABLE c RENAME TO old", "CREATE TABLE c(b text)", "INSERT INTO c VALUES ('new')"] {
        execute(&mut holder, sql);
    }
    let locks = "SELECT relation::regclass::text FROM pg_locks WHERE mode = 'AccessExclusiveLock' AND pid = pg_backend_pid()";
    let shown = while_waiting(&db, &[begin, "LOCK TABLE c", "SELECT * FROM c", locks], || execute(&mut holder, "COMMIT"));
    assert_eq!(shown[1..], ["", "new", "c"]);

    execute(&mut holder, "BEGIN");
    execute(&mut holder, "DROP TABLE c");
    let shown = while_waiting(&db, &[begin, "LOCK TABLE c"], || execute(&mut holder, "COMMIT"));
    assert_eq!(shown[1], "42P01 relation \"c\" does not exist");
}

#[test]
fn lock_table_locks_what_its_name_stands_for_after_the_wait() {
    let db = Database::in_memory().unwrap();
    let mut a = session(&db, "main");
    execute(&mut a, "CREATE SCHEMA s1; CREATE SCHEMA s2; CREATE TABLE s2.lk(x int)");
    execute(&mut a, "BEGIN; LOCK TABLE s2.lk");
    let waiter = [
        "SET search_path = s1, s2",
        "BEGIN",
        "LOCK TABLE lk IN ACCESS SHARE MODE",
        "SELECT relnamespace::regnamespace::text, mode FROM pg_locks l JOIN pg_class c ON c.oid = l.relation \
         WHERE pid = pg_backend_pid() AND relname = 'lk'",
    ];
    let seen = while_waiting(&db, &waiter, || execute(&mut a, "CREATE TABLE s1.lk(x int); COMMIT"));
    assert_eq!(seen[3], "s1|AccessShareLock");
}
