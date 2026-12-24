//! Queries whose rows PGArbor once computed differently from PostgreSQL. Expected values are PostgreSQL 18.7's.
use serde_json::json;
use support::*;

use crate::support;

#[test]
fn a_volatile_function_without_outer_references_runs_once_beside_a_lateral_one() {
    let c = Cli::new();
    c.init();
    c.sql("main", "CREATE SEQUENCE s1");
    c.sql("main", "CREATE FUNCTION numbered(int, int) RETURNS TABLE (i int, n bigint) LANGUAGE sql AS 'SELECT g, nextval(''s1'') FROM generate_series($1, $2) g'");
    let rows = c.rows("main", "SELECT v.r, f.* FROM (VALUES (1), (2)) v(r), ROWS FROM (numbered(11, 11), generate_series(r, 2)) f ORDER BY 1, 4");
    assert_eq!(rows, json!([[1, 11, 1, 1], [1, null, null, 2], [2, 11, 1, 2]]));
    assert_eq!(c.rows("main", "SELECT nextval('s1')"), json!([[2]]));
}

#[test]
fn row_types_with_a_dropped_attribute_keep_their_values_in_their_places() {
    let c = Cli::new();
    c.init();
    c.sql("main", "CREATE TABLE u (id text, gone int, enabled bool)");
    c.sql("main", "CREATE TABLE s (r u)");
    c.sql("main", "INSERT INTO s VALUES (ROW('a', 9, true))");
    c.sql("main", "ALTER TABLE u DROP COLUMN gone");
    c.sql("main", "CREATE FUNCTION f() RETURNS u LANGUAGE plpgsql AS 'declare v u; begin select id, enabled into v from (values (''b'', true)) x(id, enabled); return v; end'");
    assert_eq!(c.rows("main", "SELECT (f()).enabled, f()"), json!([[true, "(b,t)"]]));
    c.sql("main", "UPDATE s SET r.id = 'c'");
    assert_eq!(c.rows("main", "SELECT r, (r).enabled FROM s"), json!([["(c,t)", true]]));
}

#[test]
fn a_record_variable_prints_nested_row_values_as_their_types() {
    let c = Cli::new();
    c.init();
    c.sql("main", "CREATE TABLE tl (t1 int, t2 text)");
    c.sql("main", "CREATE TABLE tt (tail tl)");
    c.sql("main", "INSERT INTO tt VALUES (ROW(2, NULL))");
    c.sql("main", "CREATE TABLE seen (v text)");
    c.sql("main", "DO $$ DECLARE r record; BEGIN SELECT * INTO r FROM tt; ALTER TABLE tl DROP COLUMN t2; INSERT INTO seen VALUES (format('%s', r)); END $$");
    c.sql("main", "DO $$ DECLARE r record; v text; BEGIN SELECT * INTO r FROM tt; v := r; INSERT INTO seen VALUES (v); END $$");
    assert_eq!(c.rows("main", "SELECT v FROM seen"), json!([["(\"(2)\")"], ["(\"(2)\")"]]));
}

#[test]
fn an_uncorrelated_quantified_sub_select_reads_a_volatile_function_once() {
    let c = Cli::new();
    c.init();
    c.sql("main", "CREATE TABLE t (a int)");
    c.sql("main", "INSERT INTO t VALUES (1), (2), (3), (4), (5)");
    for (sql, count, calls) in [
        ("SELECT count(*) FROM t WHERE a IN (SELECT nextval('s'))", 1, 1),
        ("SELECT count(*) FROM t WHERE a NOT IN (SELECT nextval('s'))", 4, 1),
        ("SELECT count(*) FROM t WHERE a < ALL (SELECT nextval('s') + 10)", 5, 1),
        ("SELECT count(*) FROM t WHERE a IN (SELECT nextval('s') FROM generate_series(1, 3))", 3, 3),
        ("SELECT count(*) FROM t WHERE a < ALL (SELECT nextval('s') FROM generate_series(1, 3))", 0, 5),
    ] {
        c.sql("main", "CREATE SEQUENCE s");
        assert_eq!(c.rows("main", sql), json!([[count]]), "{sql}");
        assert_eq!(c.rows("main", "SELECT last_value FROM s"), json!([[calls]]), "{sql}");
        c.sql("main", "DROP SEQUENCE s");
    }
}

#[test]
fn intersect_and_except_read_their_inputs_before_the_first_row() {
    let c = Cli::new();
    c.init();
    c.sql("main", "CREATE TABLE t (a int)");
    c.sql("main", "INSERT INTO t VALUES (1), (2), (3)");
    for op in ["INTERSECT", "INTERSECT ALL", "EXCEPT", "EXCEPT ALL"] {
        let sql = format!("SELECT * FROM (SELECT 6 / (3 - a) FROM t {op} SELECT 6 / (3 - a) FROM t WHERE a < 3) s LIMIT 1");
        let output = c.sql("main", &sql);
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["statements"][0]["error"]["sqlstate"], json!("22012"), "{sql}");
    }
}
