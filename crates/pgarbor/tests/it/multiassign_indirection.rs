//! `SET (a[1], b, c.y) = ..`: subscripted and field entries of a multiple-column item, from a row or a
//! sub-SELECT, in UPDATE, ON CONFLICT and MERGE.
use crate::support;
use pgarbor::Database;
use support::*;

#[test]
fn entries_of_a_multiple_column_item_may_be_indirected() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TYPE c AS (x int, y int)",
        "CREATE TABLE t (k int PRIMARY KEY, a int[], b int, c c)",
        "INSERT INTO t VALUES (1, '{1,2}', 0, '(0,0)')",
        "UPDATE t SET (a[1], b, a[2], c.y) = (10, 11, 12, 13)",
        "UPDATE t SET (a[1], b, c.x) = (SELECT 20, b, 30)",
        "INSERT INTO t VALUES (1) ON CONFLICT (k) DO UPDATE SET (a[3], b) = (SELECT 40, 41)",
        "MERGE INTO t USING (VALUES (1, 50)) v (k, n) ON t.k = v.k WHEN MATCHED THEN UPDATE SET (a[4], c.y) = (v.n, 51)",
    ] {
        s.simple_query(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
    let expected = format!("{:?}", rows(&mut s, "SELECT '{20,12,40,50}'::int[], 41, ROW(30, 51)::c"));
    assert_eq!(format!("{:?}", rows(&mut s, "SELECT a, b, c FROM t")), expected);
}

#[test]
fn merge_insert_takes_parts_of_a_column() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE t (k int, a int[])",
        "MERGE INTO t USING (VALUES (1, 2)) v (k, n) ON t.k = v.k WHEN NOT MATCHED THEN INSERT (a[2], k, a[1]) VALUES (v.n, v.k, 3)",
    ] {
        s.simple_query(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
    let expected = format!("{:?}", rows(&mut s, "SELECT 1, '{3,2}'::int[]"));
    assert_eq!(format!("{:?}", rows(&mut s, "SELECT k, a FROM t")), expected);
}

/// Runs `setup`, then checks that each query answers with PostgreSQL's row, written as a SELECT of it.
fn check(setup: &[&str], queries: &[(&str, &str)]) {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for sql in setup {
        s.simple_query(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
    for (query, expected) in queries {
        let expected = format!("{:?}", rows(&mut s, expected));
        assert_eq!(format!("{:?}", rows(&mut s, query)), expected, "{query}");
    }
}

#[test]
fn a_part_assigned_through_a_view_keeps_the_rest_of_its_own_base_column() {
    check(
        &[
            "CREATE TYPE c AS (p int, q int)",
            "CREATE TABLE base (x int[], y int[], n c)",
            "INSERT INTO base VALUES ('{1,1}', '{2,2}', ROW(1, 2))",
            "CREATE VIEW v AS SELECT n AS m, y, x FROM base",
            "UPDATE v SET y[1] = 99",
            "UPDATE v SET (y[2], m.q) = (77, 9)",
            "UPDATE v SET (x[2], m.p) = (SELECT 5, 6)",
        ],
        &[("SELECT x, y, n FROM base", "SELECT '{1,5}'::int[], '{99,77}'::int[], ROW(6, 9)::c")],
    );
}

#[test]
fn the_sub_select_of_a_multiple_column_item_runs_once() {
    check(
        &[
            "CREATE SEQUENCE s",
            "CREATE TABLE t (k int PRIMARY KEY, a int[], b int, x int, y int)",
            "INSERT INTO t VALUES (1, '{0,0}', 0, 0, 0), (2, '{0,0}', 0, 0, 0)",
            // Uncorrelated: once for the statement, volatile or not.
            "UPDATE t SET (a[1], a[2], b) = (SELECT nextval('s'), nextval('s'), nextval('s'))",
            // Correlated: once for each row.
            "UPDATE t SET (x, y) = (SELECT nextval('s'), nextval('s') WHERE t.k > 0)",
            "INSERT INTO t VALUES (1) ON CONFLICT (k) DO UPDATE SET (x, y) = (SELECT nextval('s'), nextval('s') WHERE t.k > 0)",
        ],
        &[
            ("SELECT a, b FROM t WHERE k = 2", "SELECT '{1,2}'::int[], 3"),
            ("SELECT x, y FROM t WHERE k = 1", "SELECT 8, 9"),
            ("SELECT x, y FROM t WHERE k = 2", "SELECT 6, 7"),
            ("SELECT currval('s')", "SELECT 9::bigint"),
        ],
    );
}

#[test]
fn a_rule_cannot_read_new_of_a_part_that_a_sub_select_assigns() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE w (id int, a int[])",
        "CREATE TABLE log (m text)",
        "INSERT INTO w VALUES (1, '{}')",
        "CREATE RULE r AS ON UPDATE TO w DO ALSO INSERT INTO log VALUES (new.a::text || ' ' || new.id)",
    ] {
        s.simple_query(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
    for sql in [
        "UPDATE w SET (a[1], id) = (SELECT 5, 1)",
        "UPDATE w SET (a[1], a[2]) = (SELECT 5, 6)",
    ] {
        let error = s.simple_query(sql).expect_err(sql);
        assert_eq!(error.sqlstate.0, *b"0A000", "{sql}");
        assert!(error.message.starts_with("NEW variables in ON UPDATE rules cannot reference"), "{}", error.message);
    }
    // A row constructor is taken apart, and a comparison with a sub-select is no multiple assignment.
    for sql in ["UPDATE w SET (a[1], id) = (7, 1)", "UPDATE w SET a[1] = ((1, 2) = (SELECT 1, 2))::int"] {
        s.simple_query(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
    let expected = format!("{:?}", rows(&mut s, "VALUES ('{7} 1'), ('{1} 1')"));
    assert_eq!(format!("{:?}", rows(&mut s, "SELECT m FROM log")), expected);
}

#[test]
fn a_prepared_statement_may_assign_to_parts_of_columns() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE t (id int, a int[])",
        "INSERT INTO t VALUES (1, '{1,2}')",
        "PREPARE p AS UPDATE t SET a[1] = 5",
        "EXECUTE p",
        "PREPARE q (int) AS UPDATE t SET (a[$1], id) = (3, 1)",
        "EXECUTE q(2)",
        "PREPARE r (int) AS INSERT INTO t (a[1], id) VALUES ($1, 9)",
        "EXECUTE r(4)",
    ] {
        s.simple_query(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
    let expected = format!("{:?}", rows(&mut s, "VALUES (1, '{5,3}'::int[]), (9, '{4}')"));
    assert_eq!(format!("{:?}", rows(&mut s, "SELECT id, a FROM t ORDER BY id")), expected);
}

#[test]
fn a_sub_select_of_the_wrong_type_for_a_part_names_the_part() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    s.simple_query("CREATE TYPE kt AS (x int)").unwrap();
    s.simple_query("CREATE TABLE t (k kt, a int[], id int)").unwrap();
    for (sql, message) in [
        ("UPDATE t SET (k.x, id) = (SELECT '5'::text, 1)", "subfield \"x\" is of type integer but expression is of type text"),
        ("UPDATE t SET (a[1], id) = (SELECT 'x'::text, 1)", "subscripted assignment to \"a\" requires type integer but expression is of type text"),
    ] {
        let error = s.simple_query(sql).expect_err(sql);
        assert_eq!((error.sqlstate.0, error.message.as_str()), (*b"42804", message), "{sql}");
    }
}

#[test]
fn a_bad_literal_in_a_row_cast_to_a_composite_is_reported_at_the_literal() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    s.simple_query("CREATE TYPE cp AS (a int, b int)").unwrap();
    for (sql, position) in [
        ("SELECT ROW('a','b')::cp", 12),
        ("SELECT ROW(1,'b')::cp", 14),
        ("SELECT (ROW('a','b')) = ROW('a','b')::cp", 29),
        ("CREATE VIEW v AS SELECT ROW('a','b')::cp", 29),
    ] {
        let error = s.simple_query(sql).expect_err(sql);
        assert_eq!((error.sqlstate.0, error.position), (*b"22P02", Some(position)), "{sql}");
    }
}
