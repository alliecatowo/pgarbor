//! FOR KEY SHARE, which foreign key checks take, does not conflict with an UPDATE that keeps the key.
//! Expectations recorded from PostgreSQL 18.6.
use crate::support::{execute, rows, session};
use pgarbor::Database;
use pgarbor_types::Datum;
use std::time::{Duration, Instant};

const READ: &str = "SELECT id, v FROM t WHERE id = 1 FOR KEY SHARE";

fn table(db: &Database) {
    let mut s = session(db, "main");
    execute(&mut s, "CREATE TABLE t (id int PRIMARY KEY, v int)");
    execute(&mut s, "INSERT INTO t VALUES (1, 10), (2, 20), (3, 30)");
    execute(&mut s, "CREATE TABLE c (a int REFERENCES t)");
}

fn row(id: i32, v: i32) -> Vec<Vec<Datum>> {
    vec![vec![Datum::Int4(id), Datum::Int4(v)]]
}

#[test]
fn a_transaction_snapshot_locks_a_row_whose_key_stayed() {
    let db = Database::in_memory().expect("create");
    table(&db);
    let (mut a, mut b) = (session(&db, "main"), session(&db, "main"));
    execute(&mut b, "BEGIN ISOLATION LEVEL REPEATABLE READ");
    rows(&mut b, "SELECT count(*) FROM t");
    execute(&mut a, "UPDATE t SET v = 11 WHERE id = 1");
    execute(&mut a, "UPDATE t SET id = 5 WHERE id = 2");
    assert_eq!(rows(&mut b, READ), row(1, 10));
    execute(&mut b, "INSERT INTO c VALUES (1)");
    execute(&mut b, "SAVEPOINT s");
    let e = b.simple_query("SELECT id FROM t WHERE id = 2 FOR KEY SHARE").expect_err("key changed");
    assert_eq!(e.message, "could not serialize access due to concurrent update");
    execute(&mut b, "ROLLBACK TO s");
    // The lock is on the row, not only on the old version.
    let e = a.simple_query("SELECT id FROM t WHERE id = 1 FOR UPDATE NOWAIT").expect_err("locked");
    assert_eq!(e.message, "could not obtain lock on row in relation \"t\"");
    execute(&mut b, "COMMIT");
}

#[test]
fn an_update_locks_the_key_only_when_its_value_changes() {
    let db = Database::in_memory().expect("create");
    table(&db);
    let (mut a, mut b) = (session(&db, "main"), session(&db, "main"));
    execute(
        &mut a,
        "CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$BEGIN
           IF new.v < 0 THEN new.id := -new.id; END IF; RETURN new; END$$",
    );
    execute(&mut a, "CREATE TRIGGER f BEFORE UPDATE ON t FOR EACH ROW EXECUTE FUNCTION f()");
    execute(&mut a, "BEGIN");
    execute(&mut a, "UPDATE t SET id = 1, v = 11 WHERE id = 1");
    execute(&mut a, "UPDATE t SET v = -1 WHERE id = 2");
    assert_eq!(rows(&mut b, &format!("{READ} NOWAIT")), row(1, 10));
    let e = b.simple_query("SELECT id FROM t WHERE id = 2 FOR KEY SHARE NOWAIT").expect_err("locked");
    assert_eq!(e.message, "could not obtain lock on row in relation \"t\"");
    execute(&mut a, "ROLLBACK");
}

/// NOWAIT and SKIP LOCKED speak about the version the statement read. That one was only replaced under
/// the same key; the stronger lock is on a later version, and PostgreSQL waits for it.
#[test]
fn a_lock_on_a_later_version_is_waited_for() {
    let db = Database::in_memory().expect("create");
    table(&db);
    let mut watcher = session(&db, "main");
    for (then, policy, end, expected) in [
        ("SELECT 1 FROM t WHERE id = 1 FOR UPDATE", "SKIP LOCKED", "COMMIT", row(1, 10)),
        ("SELECT 1 FROM t WHERE id = 1 FOR UPDATE", "NOWAIT", "ROLLBACK", row(1, 11)),
        ("DELETE FROM t WHERE id = 1", "SKIP LOCKED", "COMMIT", Vec::new()),
    ] {
        let mut a = session(&db, "main");
        execute(&mut a, "BEGIN");
        execute(&mut a, "UPDATE t SET v = v + 1 WHERE id = 1");
        execute(&mut a, then);
        std::thread::scope(|scope| {
            let db = &db;
            let reader = scope.spawn(move || rows(&mut session(db, "main"), &format!("{READ} {policy}")));
            let start = Instant::now();
            while rows(&mut watcher, "SELECT count(*) FROM pg_locks WHERE NOT granted") != [[Datum::Int8(1)]] {
                assert!(start.elapsed() < Duration::from_secs(20), "{then}, {policy}: does not wait");
                std::thread::sleep(Duration::from_millis(5));
            }
            execute(&mut a, end);
            assert_eq!(reader.join().expect("reader"), expected, "{then}, {policy}, {end}");
        });
    }
}
