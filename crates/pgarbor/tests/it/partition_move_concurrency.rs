//! A session that waited for a row which went to another partition fails instead of missing it.
//! Expectations from PostgreSQL 18.6.
use crate::support::{execute, seen, session, while_waiting};
use pgarbor::{Database, Session};

const MOVED: &str = "40001 tuple to be locked was already moved to another partition due to concurrent update";

fn seed(db: &Database) -> Session {
    let mut s = session(db, "main");
    for sql in [
        "CREATE TABLE pt(id int, k int, PRIMARY KEY (id, k)) PARTITION BY RANGE(k)",
        "CREATE TABLE p1 PARTITION OF pt FOR VALUES FROM (0) TO (10)",
        "CREATE TABLE p2 PARTITION OF pt FOR VALUES FROM (10) TO (20)",
        "CREATE TABLE f(id int, k int, FOREIGN KEY (id, k) REFERENCES pt)",
        "INSERT INTO pt VALUES (1, 1), (2, 2)",
    ] {
        execute(&mut s, sql);
    }
    s
}

#[test]
fn a_statement_that_waited_for_a_moved_row_fails() {
    for waiting in [
        "DELETE FROM pt WHERE id = 1",
        "UPDATE pt SET k = k + 1 WHERE id = 1",
        "UPDATE p1 SET k = k + 1 WHERE id = 1",
        "SELECT * FROM p1 WHERE id = 1 FOR UPDATE",
        "MERGE INTO pt USING (VALUES (1)) s(id) ON pt.id = s.id WHEN MATCHED THEN DELETE",
        "INSERT INTO f VALUES (1, 1)",
    ] {
        let db = Database::in_memory().unwrap();
        let mut s = seed(&db);
        execute(&mut s, "BEGIN");
        execute(&mut s, "UPDATE pt SET k = 15 WHERE id = 1");
        let shown = while_waiting(&db, &[waiting], || execute(&mut s, "COMMIT"));
        assert_eq!(shown, [MOVED], "{waiting}");
        assert_eq!(seen(&mut s, "SELECT * FROM pt ORDER BY id"), "1|15; 2|2", "{waiting}");
    }
}

#[test]
fn a_move_that_was_undone_does_not_count() {
    let db = Database::in_memory().unwrap();
    let mut s = seed(&db);
    for sql in ["BEGIN", "SAVEPOINT a", "UPDATE pt SET k = 15 WHERE id = 1", "ROLLBACK TO a", "DELETE FROM pt WHERE id = 1"] {
        execute(&mut s, sql);
    }
    let shown = while_waiting(&db, &["DELETE FROM pt WHERE id = 1 RETURNING id"], || execute(&mut s, "COMMIT"));
    assert_eq!(shown, [""]);
}

#[test]
fn a_transaction_snapshot_calls_the_move_an_update() {
    let db = Database::in_memory().unwrap();
    let mut s = seed(&db);
    let mut other = session(&db, "main");
    execute(&mut other, "BEGIN ISOLATION LEVEL REPEATABLE READ");
    assert_eq!(seen(&mut other, "SELECT count(*) FROM pt"), "2");
    execute(&mut s, "UPDATE pt SET k = 15 WHERE id = 1");
    let e = "40001 could not serialize access due to concurrent update";
    assert_eq!(seen(&mut other, "DELETE FROM pt WHERE id = 1"), e);
}

/// Rows (1,1,1) and (2,2,2), stored in a partition that has its columns in another order.
fn seed_attached(db: &Database) -> Session {
    let mut s = session(db, "main");
    for sql in [
        "CREATE TABLE pt(id int, k int, v int) PARTITION BY RANGE(k)",
        "CREATE TABLE p1(junk int, v int, k int, id int)",
        "ALTER TABLE p1 DROP COLUMN junk",
        "ALTER TABLE pt ATTACH PARTITION p1 FOR VALUES FROM (0) TO (10)",
        "CREATE TABLE p2 PARTITION OF pt FOR VALUES FROM (10) TO (20)",
        "INSERT INTO pt VALUES (1, 1, 1), (2, 2, 2)",
    ] {
        execute(&mut s, sql);
    }
    s
}

#[test]
fn a_changed_row_of_a_partition_is_tested_again() {
    let merge = "MERGE INTO pt USING (VALUES (1, 50), (2, 60)) s(id, v) ON pt.id = s.id \
                 WHEN MATCHED THEN UPDATE SET v = pt.v + s.v, k = 12 \
                 WHEN NOT MATCHED THEN INSERT VALUES (s.id, 11, s.v) RETURNING merge_action(), pt.*";
    for (first, waiting, shown, left) in [
        ("UPDATE pt SET v = v + 10", "UPDATE pt SET v = v + 100, k = v WHERE v < 12 RETURNING *", "1|11|111", "1|11|111; 2|2|12"),
        ("UPDATE pt SET v = v + 10", "DELETE FROM pt WHERE v = 2 RETURNING *", "", "1|1|11; 2|2|12"),
        ("UPDATE pt SET v = v + 10", "DELETE FROM pt WHERE v <> 1 RETURNING *", "2|2|12", "1|1|11"),
        ("UPDATE pt SET k = k + 1", "UPDATE pt SET v = 9 WHERE k = 1 RETURNING *", "", "1|2|1; 2|3|2"),
        ("UPDATE pt SET v = v + 10", merge, "UPDATE|1|12|61; UPDATE|2|12|72", "1|12|61; 2|12|72"),
        ("DELETE FROM pt WHERE id = 1", merge, "INSERT|1|11|50; UPDATE|2|12|62", "1|11|50; 2|12|62"),
        ("UPDATE pt SET id = 9 WHERE id = 1", merge, "INSERT|1|11|50; UPDATE|2|12|62", "1|11|50; 2|12|62; 9|1|1"),
    ] {
        let db = Database::in_memory().unwrap();
        let mut s = seed_attached(&db);
        execute(&mut s, "BEGIN");
        execute(&mut s, first);
        let waited = while_waiting(&db, &[waiting], || execute(&mut s, "COMMIT"));
        assert_eq!(waited, [shown], "{first}; {waiting}");
        assert_eq!(seen(&mut s, "SELECT * FROM pt ORDER BY id"), left, "{first}; {waiting}");
    }
}

#[test]
fn a_changed_row_of_an_inheritance_tree_is_tested_again() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE par(a int, v int)");
    execute(&mut s, "CREATE TABLE kid(x int) INHERITS (par)");
    execute(&mut s, "INSERT INTO par VALUES (1, 1)");
    execute(&mut s, "INSERT INTO kid VALUES (2, 2, 2)");
    execute(&mut s, "BEGIN");
    execute(&mut s, "UPDATE par SET v = v + 10");
    let update = "UPDATE par SET v = v + 100 WHERE v < 5 OR a = 2 RETURNING tableoid::regclass::text, *";
    let waited = while_waiting(&db, &[update], || execute(&mut s, "COMMIT"));
    assert_eq!(waited, ["kid|2|112"]);
    assert_eq!(seen(&mut s, "SELECT * FROM par ORDER BY a"), "1|11; 2|112");
}
