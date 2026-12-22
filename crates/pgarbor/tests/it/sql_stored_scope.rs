//! The text of a view, policy, default or constraint means what it meant when it was stored: the WITH
//! queries and variables of the statement that uses it are not visible in it.

use crate::support;

use pgarbor::{Database, Session};
use support::{execute, seen, session};

/// Table `t` (policy) and view `w` show the rows whose id is in `allowed`: row 1.
fn hidden_rows(db: &Database) -> Session {
    let mut s = session(db, "main");
    for sql in [
        "CREATE ROLE r",
        "CREATE TABLE allowed(id int)",
        "INSERT INTO allowed VALUES (1)",
        "CREATE TABLE t(id int PRIMARY KEY, v int DEFAULT 0)",
        "INSERT INTO t VALUES (1, 1), (2, 2), (3, 3)",
        "CREATE POLICY p ON t USING (id IN (SELECT id FROM allowed))",
        "ALTER TABLE t ENABLE ROW LEVEL SECURITY",
        "CREATE TABLE s(id int, v int)",
        "INSERT INTO s VALUES (1, 10), (2, 20)",
        "CREATE VIEW w AS SELECT id, v FROM s WHERE id IN (SELECT id FROM allowed)",
        "CREATE VIEW cte AS WITH s(id) AS (SELECT id FROM allowed) SELECT id FROM s",
        "GRANT ALL ON t, w TO r",
        "GRANT SELECT ON allowed, cte TO r",
        "SET ROLE r",
    ] {
        execute(&mut s, sql);
    }
    s
}

#[test]
fn a_with_query_does_not_replace_a_table_of_a_policy_or_view() {
    let db = Database::in_memory().expect("create");
    let mut s = hidden_rows(&db);
    for (sql, expected) in [
        ("WITH allowed(id) AS (VALUES (2), (3)) SELECT id FROM t", "1"),
        ("WITH allowed(id) AS (VALUES (2), (3)) SELECT id FROM w", "1"),
        ("WITH s(id, v) AS (VALUES (1, 99)) SELECT id, v FROM w", "1|10"),
        ("WITH RECURSIVE allowed(id) AS (SELECT 2 UNION ALL SELECT id + 1 FROM allowed WHERE id < 3) SELECT id FROM t", "1"),
        ("WITH allowed(id) AS (VALUES (2)) SELECT (SELECT count(*) FROM t), EXISTS (SELECT FROM t WHERE id = 2)", "1|f"),
        ("WITH allowed(id) AS (VALUES (2)) SELECT t.id, w.id FROM t LEFT JOIN w ON w.id = t.id", "1|1"),
        ("WITH s(id) AS (VALUES (5)) SELECT cte.id, s.id FROM cte, s", "1|5"),
    ] {
        assert_eq!(seen(&mut s, sql), expected, "{sql}");
    }
}

#[test]
fn a_with_query_does_not_open_hidden_rows_to_writes() {
    let db = Database::in_memory().expect("create");
    let mut s = hidden_rows(&db);
    for (sql, expected) in [
        ("WITH allowed(id) AS (VALUES (2), (3)) UPDATE t SET v = 100 RETURNING id", "1"),
        ("WITH allowed(id) AS (VALUES (2), (3)) UPDATE w SET v = 100 RETURNING id", "1"),
        (
            "WITH allowed(id) AS (VALUES (7)) INSERT INTO t VALUES (7, 7)",
            "42501 new row violates row-level security policy for table \"t\"",
        ),
        ("WITH allowed(id) AS (VALUES (2), (3)) DELETE FROM w WHERE id > 1 RETURNING id", ""),
        ("WITH allowed(id) AS (VALUES (2), (3)) MERGE INTO t USING (VALUES (2)) k(k) ON id = k WHEN MATCHED THEN DELETE", ""),
        ("WITH allowed(id) AS (VALUES (2), (3)) DELETE FROM t RETURNING id", "1"),
        ("RESET ROLE", ""),
        ("SELECT id, v FROM t ORDER BY id", "2|2; 3|3"),
        ("SELECT id, v FROM s ORDER BY id", "1|100; 2|20"),
    ] {
        assert_eq!(seen(&mut s, sql), expected, "{sql}");
    }
}

#[test]
fn function_variables_do_not_reach_stored_text() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE ROLE r",
        "CREATE TABLE l(k int)",
        "INSERT INTO l VALUES (1)",
        "CREATE FUNCTION inc(i int) RETURNS int LANGUAGE sql IMMUTABLE AS 'select i + 1'",
        "CREATE TABLE g(k int PRIMARY KEY, d int DEFAULT inc(1), c int CHECK (c < 10), e int GENERATED ALWAYS AS (k * 2) STORED)",
        "CREATE VIEW gv AS SELECT k, d FROM g WHERE k IN (SELECT k FROM l)",
        "CREATE POLICY gp ON g USING (k IN (SELECT l.k FROM l))",
        "CREATE FUNCTION f() RETURNS bigint LANGUAGE plpgsql AS $$
         DECLARE k int := 1; d int := 50; c int := 60; e int := 70; i int := 80;
         BEGIN
           INSERT INTO g VALUES (1, DEFAULT, 5);
           INSERT INTO g VALUES (2, DEFAULT, 6);
           RETURN (SELECT count(*) FROM gv);
         END $$",
        "CREATE FUNCTION h() RETURNS bigint LANGUAGE plpgsql AS $$
         DECLARE k int := 2; l int := 3;
         BEGIN RETURN (SELECT count(*) FROM g); END $$",
    ] {
        execute(&mut s, sql);
    }
    assert_eq!(seen(&mut s, "SELECT f()"), "1");
    assert_eq!(seen(&mut s, "SELECT * FROM g ORDER BY k"), "1|2|5|2; 2|2|6|4");
    for sql in ["ALTER TABLE g ENABLE ROW LEVEL SECURITY", "GRANT SELECT ON g, l TO r", "SET ROLE r"] {
        execute(&mut s, sql);
    }
    assert_eq!(seen(&mut s, "SELECT h()"), "1");
}
