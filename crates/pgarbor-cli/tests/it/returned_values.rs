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

#[test]
fn a_view_over_a_function_keeps_the_columns_its_row_type_had() {
    let c = Cli::new();
    c.init();
    c.sql("main", "CREATE TABLE u (id text, n int)");
    c.sql("main", "INSERT INTO u VALUES ('a', 1), ('b', 2)");
    c.sql("main", "CREATE FUNCTION us() RETURNS SETOF u LANGUAGE sql STABLE AS 'SELECT * FROM u ORDER BY id'");
    c.sql("main", "CREATE VIEW o AS SELECT * FROM us() WITH ORDINALITY");
    c.sql("main", "CREATE VIEW r AS SELECT * FROM ROWS FROM (us(), us()) AS f(a, b, c, d)");
    for column in ["junk", "junk2"] {
        c.sql("main", &format!("ALTER TABLE u ADD COLUMN {column} text DEFAULT 'j'"));
        assert_eq!(c.rows("main", "SELECT * FROM o"), json!([["a", 1, 1], ["b", 2, 2]]));
        assert_eq!(c.rows("main", "SELECT * FROM r"), json!([["a", 1, "a", 1], ["b", 2, "b", 2]]));
    }
}

#[test]
fn a_single_composite_column_is_the_first_field_of_a_row_variable_and_the_whole_of_a_record() {
    let c = Cli::new();
    c.init();
    c.sql("main", "CREATE TYPE at AS (a int, b text)");
    c.sql("main", "CREATE TYPE wrap AS (r at)");
    c.sql("main", "CREATE TABLE t (r at)");
    c.sql("main", "INSERT INTO t VALUES (ROW(1, 'x'))");
    c.sql("main", "CREATE TABLE seen (k text, v text)");
    for (kind, ty) in [("wrap", "wrap"), ("record", "record")] {
        c.sql(
            "main",
            &format!(
                "DO $$ DECLARE v {ty}; k cursor FOR SELECT t.r FROM t; BEGIN \
                 SELECT t.r INTO v FROM t; INSERT INTO seen VALUES ('{kind}', v::text); \
                 FOR v IN SELECT t.r FROM t LOOP INSERT INTO seen VALUES ('{kind}', v::text); END LOOP; \
                 UPDATE t SET r = r RETURNING t.r INTO v; INSERT INTO seen VALUES ('{kind}', v::text); \
                 EXECUTE 'SELECT t.r FROM t' INTO v; INSERT INTO seen VALUES ('{kind}', v::text); \
                 OPEN k; FETCH k INTO v; INSERT INTO seen VALUES ('{kind}', v::text); END $$"
            ),
        );
    }
    assert_eq!(
        c.rows("main", "SELECT k, v, count(*) FROM seen GROUP BY 1, 2 ORDER BY 1"),
        json!([["record", "(\"(1,x)\")", 5], ["wrap", "(\"(1,x)\")", 5]])
    );
}

#[test]
fn a_generic_plan_is_not_planned_with_null_for_its_parameters() {
    let c = Cli::new();
    c.init();
    c.sql("main", "CREATE TABLE g (a int PRIMARY KEY)");
    c.sql("main", "CREATE TABLE pp (a int) PARTITION BY LIST (a)");
    c.sql("main", "CREATE TABLE pp1 PARTITION OF pp FOR VALUES IN (1)");
    c.sql("main", "CREATE TABLE pp2 PARTITION OF pp FOR VALUES IN (2)");
    c.sql("main", "CREATE FUNCTION plan(text) RETURNS text LANGUAGE plpgsql AS 'declare l text; o text := ''''; begin for l in execute $1 loop o := o || l || e''\\n''; end loop; return o; end'");
    let explain = "EXPLAIN (GENERIC_PLAN, COSTS OFF) SELECT * FROM g WHERE a = $1";
    assert_eq!(
        c.rows("main", &format!("SELECT plan($q${explain}$q$)")),
        json!([["Index Only Scan using g_pkey on g\n  Index Cond: (a = $1)\n"]])
    );
    let rows = c.rows("main", "EXPLAIN (GENERIC_PLAN, COSTS OFF) SELECT * FROM pp WHERE a = $1");
    assert_eq!(rows.as_array().map(Vec::len), Some(5), "{rows}");
}

#[test]
fn a_record_holding_a_composite_value_prints_no_dropped_attributes() {
    let c = Cli::new();
    c.init();
    c.sql("main", "CREATE TYPE inr AS (p int, q text, r int)");
    c.sql("main", "ALTER TYPE inr DROP ATTRIBUTE q");
    c.sql("main", "CREATE FUNCTION p2(OUT i inr, OUT n int) LANGUAGE plpgsql AS 'begin i := row(1,2); n := 3; end'");
    c.sql("main", "CREATE FUNCTION rr() RETURNS record LANGUAGE plpgsql AS 'declare v inr; begin v := row(1,2); return row(row(v,7), 8); end'");
    c.sql("main", "CREATE FUNCTION rt() RETURNS TABLE (i inr, n int) LANGUAGE plpgsql AS 'declare v inr; begin v := row(1,2); return query select v, 1; i := v; n := 2; return next; end'");
    assert_eq!(c.rows("main", "SELECT p2()"), json!([["(\"(1,2)\",3)"]]));
    assert_eq!(c.rows("main", "SELECT rr()"), json!([["(\"(\"\"(1,2)\"\",7)\",8)"]]));
    assert_eq!(c.rows("main", "SELECT rt()"), json!([["(\"(1,2)\",1)"], ["(\"(1,2)\",2)"]]));
    assert_eq!(c.rows("main", "SELECT row(row(1,2)::inr, 7)"), json!([["(\"(1,2)\",7)"]]));
    assert_eq!(c.rows("main", "SELECT r FROM (SELECT row(row(1,2)::inr, 7) r OFFSET 0) s"), json!([["(\"(1,2)\",7)"]]));
}

#[test]
fn intersect_and_except_count_each_group_of_their_left_input() {
    let c = Cli::new();
    c.init();
    let of = |op: &str| format!("SELECT g FROM (VALUES (1), (2), (1), (3), (1), (2)) l(g) {op} SELECT g FROM (VALUES (1), (1), (3), (3), (4)) r(g) ORDER BY 1");
    assert_eq!(c.rows("main", &of("INTERSECT")), json!([[1], [3]]));
    assert_eq!(c.rows("main", &of("INTERSECT ALL")), json!([[1], [1], [3]]));
    assert_eq!(c.rows("main", &of("EXCEPT")), json!([[2]]));
    assert_eq!(c.rows("main", &of("EXCEPT ALL")), json!([[1], [2], [2]]));
}
