//! A cursor runs its query as its rows are fetched, and keeps its tables in use until it is closed.

use crate::support;

use pgarbor::Database;
use support::{execute, seen, session};

#[test]
fn a_fetch_runs_under_the_role_of_the_moment() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE ROLE a", "CREATE ROLE b", "GRANT b TO a",
        "CREATE TABLE t(x int, owner name)",
        "INSERT INTO t VALUES (1, 'a'), (2, 'b'), (3, 'a'), (4, 'b')",
        "CREATE POLICY p ON t USING (owner = current_user)",
        "ALTER TABLE t ENABLE ROW LEVEL SECURITY",
        "GRANT SELECT ON t TO a",
        "SET ROLE a",
        "BEGIN",
        "DECLARE k CURSOR FOR SELECT x FROM t",
        "DECLARE h CURSOR WITH HOLD FOR SELECT x FROM t",
        "DECLARE n CURSOR FOR SELECT current_user::text, x FROM generate_series(1, 3) x",
    ] {
        execute(&mut s, sql);
    }
    assert_eq!(seen(&mut s, "FETCH 1 FROM n"), "a|1");
    execute(&mut s, "SET LOCAL ROLE b");
    assert_eq!(seen(&mut s, "FETCH ALL FROM k"), "2; 4");
    assert_eq!(seen(&mut s, "FETCH ALL FROM n"), "b|2; b|3");
    // What is left of a held cursor is read when its transaction commits.
    execute(&mut s, "COMMIT");
    assert_eq!(seen(&mut s, "SELECT current_user::text"), "a");
    assert_eq!(seen(&mut s, "FETCH ALL FROM h"), "2; 4");
}

#[test]
fn a_cursor_keeps_its_snapshot_and_fails_when_it_reads_the_bad_row() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE e(x int)", "INSERT INTO e VALUES (1), (2), (0), (3)",
        "BEGIN", "DECLARE k CURSOR FOR SELECT x FROM e", "DECLARE d CURSOR FOR SELECT 10 / x FROM e",
        "INSERT INTO e VALUES (9)", "DELETE FROM e WHERE x = 2",
    ] {
        execute(&mut s, sql);
    }
    assert_eq!(seen(&mut s, "FETCH ALL FROM k"), "1; 2; 0; 3");
    assert_eq!(seen(&mut s, "FETCH 2 FROM d"), "10; 5");
    execute(&mut s, "SAVEPOINT p");
    assert_eq!(seen(&mut s, "FETCH 1 FROM d"), "22012 division by zero");
    execute(&mut s, "ROLLBACK TO p");
    assert_eq!(seen(&mut s, "FETCH 1 FROM d"), "55000 portal \"d\" cannot be run");
}

#[test]
fn a_procedure_may_commit_inside_a_cursor_loop() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE e(x int)", "INSERT INTO e VALUES (1), (2), (3)",
        "CREATE PROCEDURE p() LANGUAGE plpgsql AS $$ DECLARE c CURSOR FOR SELECT x FROM e ORDER BY x; BEGIN \
         FOR r IN c LOOP INSERT INTO e VALUES (r.x + 10); COMMIT; END LOOP; END $$",
        "CALL p()",
    ] {
        execute(&mut s, sql);
    }
    assert_eq!(seen(&mut s, "SELECT x FROM e ORDER BY x"), "1; 2; 3; 11; 12; 13");
}

#[test]
fn a_table_in_use_cannot_be_changed() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE t(a int PRIMARY KEY, b int)", "INSERT INTO t VALUES (1, 1), (2, 2)",
        "CREATE MATERIALIZED VIEW m AS SELECT 1 AS a", "CREATE TABLE r(a int CONSTRAINT rk REFERENCES t)",
        "CREATE FUNCTION f() RETURNS int LANGUAGE plpgsql AS 'BEGIN TRUNCATE t CASCADE; RETURN 1; END'",
    ] {
        execute(&mut s, sql);
    }
    let used = |command: &str, name: &str| {
        format!("55006 cannot {command} \"{name}\" because it is being used by active queries in this session")
    };
    for (sql, command, name) in [
        ("DROP TABLE t CASCADE", "DROP TABLE", "t"),
        ("TRUNCATE t CASCADE", "TRUNCATE", "t"),
        ("ALTER TABLE t ADD c int", "ALTER TABLE", "t"),
        ("ALTER TABLE r DROP CONSTRAINT rk", "ALTER TABLE", "t"),
        ("CREATE INDEX ON t(b)", "CREATE INDEX", "t"),
        ("REFRESH MATERIALIZED VIEW m", "REFRESH MATERIALIZED VIEW", "m"),
    ] {
        for open in ["BEGIN", "DECLARE k CURSOR FOR SELECT * FROM t, m", "FETCH ALL FROM k"] {
            execute(&mut s, open);
        }
        assert_eq!(seen(&mut s, sql), used(command, name), "{sql}");
        execute(&mut s, "ROLLBACK");
    }
    assert_eq!(seen(&mut s, "SELECT f() FROM t"), used("TRUNCATE", "t"));
    let in_loop = "DO $$ DECLARE r record; BEGIN FOR r IN SELECT * FROM t LOOP TRUNCATE t CASCADE; END LOOP; END $$";
    assert_eq!(seen(&mut s, in_loop), used("TRUNCATE", "t"));
    for sql in [
        // A closed cursor, one that was rolled back and one that is held use nothing.
        "BEGIN", "DECLARE k CURSOR FOR SELECT * FROM t", "CLOSE k", "SAVEPOINT p",
        "DECLARE k CURSOR FOR SELECT * FROM t", "ROLLBACK TO p", "DECLARE h CURSOR WITH HOLD FOR SELECT a FROM t", "COMMIT",
        "TRUNCATE t CASCADE",
        // The cursor is closed before ON COMMIT DROP.
        "BEGIN", "CREATE TEMP TABLE d(a int) ON COMMIT DROP", "DECLARE k CURSOR FOR SELECT * FROM d", "COMMIT",
    ] {
        execute(&mut s, sql);
    }
    assert_eq!(seen(&mut s, "FETCH ALL FROM h"), "1; 2");
}
