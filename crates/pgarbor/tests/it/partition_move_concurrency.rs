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

/// PostgreSQL 18.6 truncates here: a table created meanwhile by another session is no error, and so none
/// that the function's handler could see.
#[test]
fn truncate_in_an_exception_block_waits_for_other_ddl() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    // The index entries are forgotten in the catalog, so this TRUNCATE has to wait for its lock.
    execute(&mut s, "CREATE TABLE t(a int)");
    execute(&mut s, "CREATE INDEX ON t (a)");
    execute(&mut s, "INSERT INTO t VALUES (1), (2)");
    execute(
        &mut s,
        "CREATE FUNCTION empty_t() RETURNS text LANGUAGE plpgsql AS $$ \
         BEGIN TRUNCATE t; RETURN 'truncated'; EXCEPTION WHEN OTHERS THEN RETURN sqlerrm; END $$",
    );
    execute(&mut s, "BEGIN");
    // A view is DDL that still takes the catalog lock alone, so the TRUNCATE below (parallel DDL, which only
    // shares it) waits for it. PostgreSQL does not make the TRUNCATE wait; its output is the same.
    execute(&mut s, "CREATE VIEW other AS SELECT 1 AS a");
    let shown = while_waiting(&db, &["BEGIN", "INSERT INTO t VALUES (3)", "SELECT empty_t()", "SELECT count(*) FROM t", "COMMIT"], || {
        execute(&mut s, "COMMIT");
    });
    assert_eq!(shown[2..4], ["truncated", "0"]);
}

/// A table with no index and no recorded size is truncated beside another transaction's schema change, as
/// in PostgreSQL.
#[test]
fn truncate_of_a_plain_table_does_not_wait_for_other_ddl() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t(a int)");
    execute(&mut s, "INSERT INTO t VALUES (1), (2)");
    execute(&mut s, "BEGIN");
    execute(&mut s, "CREATE VIEW other AS SELECT 1 AS a");
    let mut beside = session(&db, "main");
    execute(&mut beside, "SET statement_timeout = '30s'");
    execute(&mut beside, "TRUNCATE t");
    assert_eq!(seen(&mut beside, "SELECT count(*) FROM t"), "0");
    execute(&mut s, "COMMIT");
    assert_eq!(seen(&mut s, "SELECT count(*) FROM t, other"), "0");
}

/// A function that changes the catalog after another session did, in one statement of a longer transaction:
/// what the other session created stays there for everyone.
#[test]
fn a_function_that_changes_the_catalog_keeps_the_tables_of_others() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE FUNCTION make_mine() RETURNS text LANGUAGE plpgsql AS $$ \
         BEGIN PERFORM pg_advisory_xact_lock(1); CREATE TABLE mine(a int); RETURN 'made'; END $$",
    );
    execute(&mut s, "SELECT pg_advisory_lock(1)");
    let statements = ["BEGIN", "SELECT make_mine()", "COMMIT", "SELECT count(*) FROM theirs"];
    let shown = while_waiting(&db, &statements, || {
        execute(&mut s, "CREATE TABLE theirs(a int)");
        execute(&mut s, "SELECT pg_advisory_unlock(1)");
    });
    assert_eq!([&shown[1], &shown[3]], ["made", "0"]);
    assert_eq!(seen(&mut s, "SELECT count(*) FROM theirs"), "0");
    assert_eq!(seen(&mut s, "SELECT count(*) FROM mine"), "0");
}
