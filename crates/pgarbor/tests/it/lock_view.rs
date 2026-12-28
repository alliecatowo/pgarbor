//! What `pg_locks` shows of a transaction. Expectations recorded from PostgreSQL 18.6.
use crate::support::{execute, rows, session};
use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use std::sync::mpsc;
use std::time::{Duration, Instant};

fn texts(s: &mut Session, sql: &str) -> Vec<String> {
    let text = |d| match d {
        Datum::Text(t) => t.to_string(),
        other => format!("{other:?}"),
    };
    rows(s, sql).into_iter().flatten().map(text).collect()
}

/// `relation mode fastpath` of the locks on tables and indexes of the schema.
fn relations(s: &mut Session) -> Vec<String> {
    texts(
        s,
        "SELECT (relation::regclass::text || ' ' || mode || ' ' || fastpath) COLLATE \"C\" FROM pg_locks \
         WHERE locktype = 'relation' AND relation >= 16384 ORDER BY 1",
    )
}

#[test]
fn a_statement_locks_the_indexes_of_its_tables_in_one_mode() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (id int PRIMARY KEY, v int)");
    execute(&mut s, "INSERT INTO t VALUES (1, 1), (2, 2)");
    execute(&mut s, "CREATE TABLE f (a int REFERENCES t)");
    for (sql, expected) in [
        ("SELECT * FROM t", &["t AccessShareLock true", "t_pkey AccessShareLock true"][..]),
        ("UPDATE t SET v = 1 WHERE id = 2", &["t RowExclusiveLock true", "t_pkey RowExclusiveLock true"]),
        // The check of the foreign key looks for the old key in both tables.
        (
            "DELETE FROM t WHERE id = 2",
            &[
                "f RowShareLock true",
                "t RowExclusiveLock true",
                "t RowShareLock true",
                "t_pkey RowExclusiveLock true",
                "t_pkey RowShareLock true",
            ],
        ),
        ("DELETE FROM t WHERE id = 9", &["t RowExclusiveLock true", "t_pkey RowExclusiveLock true"]),
        ("SELECT * FROM t FOR UPDATE", &["t RowShareLock true", "t_pkey RowShareLock true"]),
        ("INSERT INTO t VALUES (3, 3)", &["t RowExclusiveLock true"]),
        ("LOCK TABLE t IN SHARE MODE", &["t ShareLock false"]),
        ("INSERT INTO f VALUES (1)", &["f RowExclusiveLock true", "t RowShareLock true", "t_pkey RowShareLock true"]),
    ] {
        execute(&mut s, "BEGIN");
        execute(&mut s, sql);
        assert_eq!(relations(&mut s), expected, "{sql}");
        execute(&mut s, "ROLLBACK");
    }
}

#[test]
fn an_advisory_key_is_one_row_for_each_mode() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "BEGIN");
    execute(&mut s, "SELECT pg_advisory_lock(1), pg_advisory_lock(1), pg_advisory_xact_lock(1)");
    execute(&mut s, "SELECT pg_advisory_lock_shared(1)");
    let modes = texts(&mut s, "SELECT mode FROM pg_locks WHERE locktype = 'advisory' ORDER BY mode");
    assert_eq!(modes, ["ExclusiveLock", "ShareLock"]);
    execute(&mut s, "ROLLBACK");
}

/// The first session that waits for a row has the tuple and waits for the transaction; the next waits for the tuple.
#[test]
fn the_queue_for_a_row() {
    let db = Database::in_memory().expect("create");
    let mut holder = session(&db, "main");
    execute(&mut holder, "CREATE TABLE t (id int PRIMARY KEY, v int)");
    execute(&mut holder, "INSERT INTO t VALUES (1, 1)");
    execute(&mut holder, "BEGIN");
    execute(&mut holder, "UPDATE t SET v = 2");
    let (done, finished) = mpsc::channel();
    let mut watcher = session(&db, "main");
    let mut waiters = Vec::new();
    for (queued, sql) in [(1, "UPDATE t SET v = 3"), (2, "SELECT * FROM t FOR UPDATE")] {
        let (db, done) = (db.clone(), done.clone());
        waiters.push(std::thread::spawn(move || {
            let mut s = session(&db, "main");
            let result = s.simple_query(sql).map(drop).map_err(|e| e.message.clone());
            done.send(result).expect("the test waits");
        }));
        let deadline = Instant::now() + Duration::from_secs(20);
        while rows(&mut watcher, "SELECT 1 FROM pg_locks WHERE NOT granted").len() < queued {
            assert!(Instant::now() < deadline, "{sql} does not wait");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    let queue = texts(
        &mut watcher,
        "SELECT concat_ws(' ', locktype, relation::regclass, page, tuple, mode, granted) COLLATE \"C\" FROM pg_locks \
         WHERE locktype = 'tuple' OR NOT granted ORDER BY 1",
    );
    assert_eq!(queue, ["transactionid ShareLock f", "tuple t 0 1 AccessExclusiveLock f", "tuple t 0 1 ExclusiveLock t"]);
    let events = "SELECT wait_event FROM pg_stat_activity WHERE wait_event_type = 'Lock' ORDER BY 1";
    assert_eq!(texts(&mut watcher, events), ["transactionid", "tuple"]);
    execute(&mut holder, "COMMIT");
    for waiter in waiters {
        waiter.join().expect("waiter");
        assert_eq!(finished.recv().expect("a result"), Ok(()));
    }
}

#[test]
fn a_strong_lock_on_another_branch_leaves_the_fast_path() {
    let db = Database::in_memory().expect("create");
    let mut main = session(&db, "main");
    execute(&mut main, "CREATE TABLE t (v int)");
    db.create_branch("other", "main").expect("branch");
    let mut other = session(&db, "other");
    execute(&mut other, "BEGIN; LOCK TABLE t IN ACCESS EXCLUSIVE MODE");
    execute(&mut main, "BEGIN; SELECT * FROM t");
    assert_eq!(relations(&mut main), ["t AccessShareLock true"]);
}
