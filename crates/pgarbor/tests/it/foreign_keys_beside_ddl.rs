//! Foreign keys while another session changes the tables' definitions. A referential action or check that
//! waits for that session's lock has to work with what it committed: the indexes, columns and partitions of
//! before are gone or incomplete. Outcomes are PostgreSQL 18.7's.

use crate::support;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use support::{execute, rows, session};

/// Run `change` in an open transaction of a second session, then `statement` in `s`, and commit the change
/// once the statement waits for one of its locks or, needing none that conflicts, has ended. Returns whether it
/// waited, and its error if any.
fn beside(db: &Database, s: &mut Session, change: &[&str], statement: &str) -> (bool, Option<String>) {
    let (ready, changed) = mpsc::channel();
    let ended = AtomicBool::new(false);
    execute(s, "SET statement_timeout = '60s'");
    std::thread::scope(|scope| {
        let holder = scope.spawn(|| {
            let ready = ready;
            let mut other = session(db, "main");
            let mut watcher = session(db, "main");
            execute(&mut other, "BEGIN");
            change.iter().for_each(|sql| {
                execute(&mut other, sql);
            });
            ready.send(()).expect("the test thread");
            let start = Instant::now();
            let mut waited = false;
            while !waited && !ended.load(Ordering::SeqCst) {
                assert!(start.elapsed() < Duration::from_secs(30), "neither waited nor ended: {statement}");
                std::thread::sleep(Duration::from_millis(2));
                waited = rows(&mut watcher, "SELECT count(*) FROM pg_locks WHERE NOT granted") != [[Datum::Int8(0)]];
            }
            execute(&mut other, "COMMIT");
            waited
        });
        changed.recv().expect("the change");
        let error = s.simple_query(statement).err().map(|e| e.message.clone());
        ended.store(true, Ordering::SeqCst);
        (holder.join().expect("the second session"), error)
    })
}

fn database(setup: &[&str]) -> (tempfile::TempDir, Database, Session) {
    let dir = tempfile::tempdir().expect("temporary directory");
    let db = Database::create(dir.path().join("t.pgarbor"), Default::default()).expect("new database");
    let mut s = session(&db, "main");
    setup.iter().for_each(|sql| {
        execute(&mut s, sql);
    });
    (dir, db, s)
}

/// The keys of `ch`, `-1` for NULL.
fn keys(s: &mut Session) -> Vec<i64> {
    rows(s, "SELECT coalesce(k, -1)::int8 FROM ch ORDER BY 1")
        .iter()
        .map(|r| match r[0] {
            Datum::Int8(k) => k,
            ref other => panic!("not an int8: {other:?}"),
        })
        .collect()
}

const CHANGES: &[(&str, &[&str])] = &[
    ("index created", &["CREATE INDEX later ON ch (k)"]),
    ("index dropped", &["DROP INDEX ix"]),
    ("index rebuilt", &["REINDEX INDEX ix"]),
    ("table clustered", &["CLUSTER ch USING ix"]),
    ("table rewritten", &["ALTER TABLE ch ALTER COLUMN n TYPE bigint"]),
    ("key type changed", &["ALTER TABLE ch ALTER COLUMN k TYPE bigint"]),
    ("column added", &["ALTER TABLE ch ADD COLUMN z int DEFAULT 7"]),
];

#[test]
fn referential_actions_see_the_referencing_table_as_committed() {
    // The action, the keys an update of 1 to 10 leaves, those a delete of 1 leaves, and whether it refuses.
    let actions: &[(&str, &[i64], &[i64], bool)] = &[
        ("CASCADE", &[10, 10], &[], false),
        ("SET NULL", &[-1, -1], &[-1, -1], false),
        ("SET DEFAULT", &[2, 2], &[2, 2], false),
        ("RESTRICT", &[1, 1], &[1, 1], true),
        ("NO ACTION", &[1, 1], &[1, 1], true),
    ];
    for (change, sql) in CHANGES {
        for &(action, updated, deleted, refuses) in actions {
            for (statement, left) in [("UPDATE par SET k = 10 WHERE k = 1", updated), ("DELETE FROM par WHERE k = 1", deleted)] {
                let table = format!(
                    "CREATE TABLE ch (k int DEFAULT 2 REFERENCES par ON UPDATE {action} ON DELETE {action}, n int)"
                );
                let mut setup = vec![
                    "CREATE TABLE par (k int PRIMARY KEY)",
                    &table,
                    "INSERT INTO par VALUES (1), (2)",
                    "INSERT INTO ch VALUES (1, 1), (1, 2)",
                ];
                if *change != "index created" {
                    setup.push("CREATE INDEX ix ON ch (k)");
                }
                let (_dir, db, mut s) = database(&setup);
                let (waited, error) = beside(&db, &mut s, sql, statement);
                // An action that writes always conflicts with these changes.
                assert!(waited || refuses, "did not wait: {action}, {change}, {statement}");
                let case = format!("{action}, {change}, {statement}: {error:?}");
                assert_eq!(error.is_some(), refuses, "{case}");
                assert_eq!(keys(&mut s), left, "{case}");
                // The indexes made or remade beside the action hold every row it left.
                execute(&mut s, "SET enable_seqscan = off");
                assert_eq!(keys(&mut s), left, "{case}");
            }
        }
    }
}

#[test]
fn a_deferred_check_at_commit_sees_the_referencing_table_as_committed() {
    for (change, sql) in [("index created", "CREATE INDEX ix ON ch (k)"), ("index dropped", "DROP INDEX ch_n")] {
        for isolation in ["READ COMMITTED", "REPEATABLE READ", "SERIALIZABLE"] {
            let (_dir, db, mut s) = database(&[
                "CREATE TABLE par (k int PRIMARY KEY)",
                "CREATE TABLE ch (k int REFERENCES par DEFERRABLE INITIALLY DEFERRED, n int)",
                "CREATE INDEX ch_n ON ch (k)",
                "INSERT INTO par VALUES (1)",
                "INSERT INTO ch VALUES (1, 1)",
            ]);
            execute(&mut s, &format!("BEGIN ISOLATION LEVEL {isolation}"));
            execute(&mut s, "DELETE FROM par");
            let error = beside(&db, &mut s, &[sql], "COMMIT").1.unwrap_or_default();
            assert!(error.starts_with("update or delete on table \"par\" violates"), "{change}, {isolation}: {error}");
            assert_eq!(rows(&mut s, "SELECT k FROM par").len(), 1, "{change}, {isolation}");
        }
    }
}

#[test]
fn partitions_of_the_referencing_table_are_those_committed() {
    let changes: &[&[&str]] = &[
        &["CREATE TABLE ch3 PARTITION OF ch FOR VALUES FROM (20) TO (30)", "INSERT INTO ch VALUES (1, 21)"],
        &["ALTER TABLE ch DETACH PARTITION ch2"],
        &["CREATE INDEX later ON ch (k)"],
    ];
    for &change in changes {
        let (_dir, db, mut s) = database(&[
            "CREATE TABLE par (k int PRIMARY KEY)",
            "CREATE TABLE ch (k int REFERENCES par ON UPDATE CASCADE, n int) PARTITION BY RANGE (n)",
            "CREATE TABLE ch1 PARTITION OF ch FOR VALUES FROM (0) TO (10)",
            "CREATE TABLE ch2 PARTITION OF ch FOR VALUES FROM (10) TO (20)",
            "INSERT INTO par VALUES (1)",
            "INSERT INTO ch VALUES (1, 1), (1, 11)",
        ]);
        assert_eq!(beside(&db, &mut s, change, "UPDATE par SET k = 10").1, None, "{change:?}");
        assert!(keys(&mut s).iter().all(|k| *k == 10), "{change:?}: {:?}", keys(&mut s));
        // A detached partition keeps its own key on the parent.
        if change[0].contains("DETACH") {
            assert_eq!(rows(&mut s, "SELECT k FROM ch2"), [[Datum::Int4(10)]]);
        }
    }
}

#[test]
fn a_dropped_key_is_no_longer_enforced() {
    for change in ["ALTER TABLE ch DROP CONSTRAINT ch_k_fkey", "ALTER TABLE ch DROP COLUMN k", "DROP TABLE ch"] {
        let (_dir, db, mut s) = database(&[
            "CREATE TABLE par (k int PRIMARY KEY)",
            "CREATE TABLE ch (k int REFERENCES par, n int)",
            "INSERT INTO par VALUES (1)",
            "INSERT INTO ch VALUES (1, 1)",
        ]);
        assert_eq!(beside(&db, &mut s, &[change], "DELETE FROM par").1, None, "{change}");
        assert!(rows(&mut s, "SELECT k FROM par").is_empty(), "{change}");
    }
}

#[test]
fn a_new_row_is_checked_against_the_referenced_table_as_committed() {
    let changes = [
        "REINDEX INDEX par_pkey",
        "ALTER TABLE par ADD COLUMN z int DEFAULT 1",
        "ALTER TABLE par ALTER COLUMN v TYPE bigint",
        "CLUSTER par USING par_pkey",
    ];
    for change in changes {
        for (key, stored) in [(1, 1), (2, 0)] {
            let (_dir, db, mut s) = database(&[
                "CREATE TABLE par (k int PRIMARY KEY, v int)",
                "CREATE TABLE ch (k int REFERENCES par)",
                "INSERT INTO par VALUES (1, 0)",
            ]);
            let (_, error) = beside(&db, &mut s, &[change], &format!("INSERT INTO ch VALUES ({key})"));
            match error {
                None => assert_eq!(stored, 1, "{change}, {key}"),
                Some(message) => {
                    assert!(message.starts_with("insert or update on table \"ch\" violates"), "{change}: {message}");
                    assert_eq!(stored, 0, "{change}, {key}");
                }
            }
            assert_eq!(rows(&mut s, "SELECT * FROM ch").len(), stored, "{change}, {key}");
        }
    }
}

#[test]
fn a_key_locks_only_the_partitions_that_can_hold_it() {
    let (_dir, db, mut s) = database(&[
        "CREATE TABLE p (k int PRIMARY KEY) PARTITION BY RANGE (k)",
        "CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (10)",
        "CREATE TABLE p2 PARTITION OF p FOR VALUES FROM (10) TO (20)",
        "CREATE TABLE ch (id int, k int REFERENCES p ON DELETE CASCADE, PRIMARY KEY (id, k)) PARTITION BY RANGE (k)",
        "CREATE TABLE ch1 PARTITION OF ch FOR VALUES FROM (0) TO (10)",
        "CREATE TABLE ch2 PARTITION OF ch FOR VALUES FROM (10) TO (20)",
        "INSERT INTO p VALUES (1), (2), (11)",
        "INSERT INTO ch VALUES (1, 1), (2, 11)",
    ]);
    let mut other = session(&db, "main");
    execute(&mut other, "BEGIN");
    execute(&mut other, "LOCK TABLE ONLY p2, ch2");
    execute(&mut s, "SET lock_timeout = '500ms'");
    execute(&mut s, "INSERT INTO ch VALUES (3, 2)");
    execute(&mut s, "UPDATE ch SET k = 2 WHERE k = 1");
    execute(&mut s, "DELETE FROM p WHERE k = 2");
    execute(&mut other, "ROLLBACK");
    assert_eq!(keys(&mut s), [11]);
}

#[test]
fn a_snapshot_insert_that_waited_for_a_dropped_key_writes_its_row_once() {
    let (_dir, db, mut s) = database(&[
        "CREATE TABLE p (k int PRIMARY KEY)",
        "CREATE TABLE ch (id int PRIMARY KEY, k int REFERENCES p)",
        "CREATE TABLE o (k int REFERENCES p)",
        "INSERT INTO p VALUES (1)",
    ]);
    execute(&mut s, "BEGIN ISOLATION LEVEL REPEATABLE READ");
    let (waited, error) = beside(&db, &mut s, &["DROP TABLE o"], "INSERT INTO ch VALUES (1, 1)");
    assert!(waited);
    assert_eq!(error, None);
    execute(&mut s, "COMMIT");
    assert_eq!(keys(&mut s), [1]);
}

/// A check or action leaves a partition whose detach is pending out of its query, so it does not lock it,
/// under either isolation level and whatever the transaction's own queries still read.
#[test]
fn a_partition_with_a_pending_detach_is_not_locked() {
    for isolation in ["READ COMMITTED", "REPEATABLE READ"] {
        let (_dir, db, mut s) = database(&[
            "CREATE TABLE pk (k int PRIMARY KEY) PARTITION BY LIST (k)",
            "CREATE TABLE pk1 PARTITION OF pk FOR VALUES IN (1)",
            "CREATE TABLE pk2 PARTITION OF pk FOR VALUES IN (2)",
            "CREATE TABLE ch (k int REFERENCES pk)",
            "INSERT INTO pk VALUES (1), (2)",
            "INSERT INTO ch VALUES (2)",
        ]);
        execute(&mut s, &format!("BEGIN ISOLATION LEVEL {isolation}"));
        execute(&mut s, "SELECT * FROM pk");

        // The detach commits that it is pending, then gives up waiting for the reader.
        let mut other = session(&db, "main");
        execute(&mut other, "SET statement_timeout = '200ms'");
        let gave_up = other.simple_query("ALTER TABLE pk DETACH PARTITION pk1 CONCURRENTLY").err();
        assert_eq!(gave_up.map(|e| e.message.clone()).as_deref(), Some("canceling statement due to statement timeout"));
        execute(&mut other, "BEGIN");
        execute(&mut other, "LOCK TABLE pk1 IN EXCLUSIVE MODE");

        execute(&mut s, "SET statement_timeout = '20s'");
        execute(&mut s, "INSERT INTO ch VALUES (2)");
        let error = s.simple_query("UPDATE ch SET k = 1").err().map(|e| e.message.clone());
        let refused = "insert or update on table \"ch\" violates foreign key constraint \"ch_k_fkey\"";
        assert_eq!(error.as_deref(), Some(refused), "{isolation}");
        execute(&mut other, "ROLLBACK");
        execute(&mut s, "ROLLBACK");
    }
}

#[test]
fn an_action_does_not_lock_a_referencing_partition_with_a_pending_detach() {
    let (_dir, db, mut s) = database(&[
        "CREATE TABLE pk (k int PRIMARY KEY)",
        "CREATE TABLE ch (k int REFERENCES pk ON DELETE CASCADE) PARTITION BY LIST ((k % 10))",
        "CREATE TABLE ch1 PARTITION OF ch FOR VALUES IN (1)",
        "CREATE TABLE ch2 PARTITION OF ch FOR VALUES IN (2)",
        "INSERT INTO pk VALUES (1), (2)",
        "INSERT INTO ch VALUES (2)",
    ]);
    // The transaction that deletes still reads the partition in its own queries.
    execute(&mut s, "BEGIN ISOLATION LEVEL REPEATABLE READ");
    execute(&mut s, "SELECT * FROM ch");
    let mut other = session(&db, "main");
    execute(&mut other, "SET statement_timeout = '200ms'");
    let gave_up = other.simple_query("ALTER TABLE ch DETACH PARTITION ch1 CONCURRENTLY").err();
    assert_eq!(gave_up.map(|e| e.message.clone()).as_deref(), Some("canceling statement due to statement timeout"));
    execute(&mut other, "BEGIN");
    execute(&mut other, "LOCK TABLE ch1 IN EXCLUSIVE MODE");

    execute(&mut s, "SET statement_timeout = '20s'");
    execute(&mut s, "DELETE FROM pk");
    assert_eq!(keys(&mut s), Vec::<i64>::new());
    execute(&mut other, "ROLLBACK");
    execute(&mut s, "ROLLBACK");
}
