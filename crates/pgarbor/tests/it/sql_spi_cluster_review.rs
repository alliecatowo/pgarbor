use crate::support;
use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

#[test]
fn stored_geometric_values_report_their_short_varlena_size() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t(a path, b polygon)");
    execute(&mut s, "INSERT INTO t VALUES ('[(0,0),(1,1)]', '((0,0),(1,1))')");
    assert_eq!(
        rows(&mut s, "SELECT pg_column_size(a), pg_column_size(b) FROM t"),
        vec![vec![Datum::Int4(45), Datum::Int4(69)]]
    );
}

#[test]
fn replacing_a_function_with_the_same_body_analyses_it_again() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let create = "CREATE OR REPLACE FUNCTION f() RETURNS boolean LANGUAGE plpgsql AS \
        'BEGIN RETURN (SELECT NULL::int = NULL); END'";
    execute(&mut s, create);
    execute(&mut s, "SET transform_null_equals = on");
    assert_eq!(rows(&mut s, "SELECT f()"), vec![vec![Datum::Bool(true)]]);
    execute(&mut s, "SET transform_null_equals = off");
    assert_eq!(rows(&mut s, "SELECT f()"), vec![vec![Datum::Bool(true)]]);
    execute(&mut s, create);
    assert_eq!(rows(&mut s, "SELECT f()"), vec![vec![Datum::Null]]);
}

#[test]
fn cluster_on_a_point_gist_index_follows_the_z_order() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t(i int, p point)");
    execute(&mut s, "INSERT INTO t VALUES (5,'(5,5)'), (0,NULL), (1,'(1,1)'), (-1,'(-1,-1)'), (3,'(3,3)')");
    execute(&mut s, "CREATE INDEX g ON t USING gist (p)");
    execute(&mut s, "CLUSTER t USING g");
    let want: Vec<Vec<Datum>> = [-1, 1, 3, 5, 0].into_iter().map(|i| vec![Datum::Int4(i)]).collect();
    // Negative coordinates have the sign bit flipped, so they come first.
    assert_eq!(rows(&mut s, "SELECT i FROM t"), want);
}

/// The points take several index pages, a ninth of them is NULL. Order from PostgreSQL 18.6.
#[test]
fn cluster_on_a_point_gist_index_of_several_pages() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t(id int, p point)");
    execute(
        &mut s,
        "INSERT INTO t SELECT g, CASE WHEN g % 9 = 0 THEN NULL ELSE point((g * 7919) % 1000 - 500, (g * 104729) % 997) END \
         FROM generate_series(1, 3000) g",
    );
    execute(&mut s, "CREATE INDEX g ON t USING gist (p)");
    execute(&mut s, "CLUSTER t USING g");
    let order = "SELECT md5(string_agg(id::text, ',' ORDER BY ctid)) = '557d6dac6e9ea37fdf41213a56a6ff72' FROM t";
    assert_eq!(rows(&mut s, order), vec![vec![Datum::Bool(true)]]);
}

#[test]
fn functions_reach_the_prepared_statements_of_the_session() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "PREPARE p(int) AS SELECT $1 AS a");
    execute(&mut s, "DO $$ BEGIN CREATE TABLE z AS EXECUTE p(7); END $$");
    assert_eq!(rows(&mut s, "SELECT a FROM z"), vec![vec![Datum::Int4(7)]]);
    execute(&mut s, "DO $$ BEGIN EXECUTE 'PREPARE q AS SELECT 2 AS b'; CREATE TABLE y AS EXECUTE q; END $$");
    execute(&mut s, "EXECUTE q");
    assert_eq!(rows(&mut s, "SELECT b FROM y"), vec![vec![Datum::Int4(2)]]);
    let e = s.simple_query("DO $$ BEGIN EXECUTE 'PREPARE q AS SELECT 3'; END $$").unwrap_err();
    assert_eq!(e.sqlstate.code(), "42P05");
}

#[test]
fn altering_a_function_analyses_it_again() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE FUNCTION f() RETURNS boolean LANGUAGE plpgsql AS 'BEGIN RETURN (SELECT NULL::int = NULL); END'");
    execute(&mut s, "SET transform_null_equals = on");
    assert_eq!(rows(&mut s, "SELECT f()"), vec![vec![Datum::Bool(true)]]);
    execute(&mut s, "SET transform_null_equals = off");
    execute(&mut s, "ALTER FUNCTION f() COST 10");
    assert_eq!(rows(&mut s, "SELECT f()"), vec![vec![Datum::Null]]);
}

#[test]
fn the_print_strict_params_setting_lists_the_parameters() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE u(id int)");
    execute(&mut s, "SET plpgsql.print_strict_params = on");
    let e = s
        .simple_query("DO $$ DECLARE r record; n int := 5; BEGIN SELECT * INTO STRICT r FROM u WHERE id = n; END $$")
        .unwrap_err();
    assert_eq!(e.detail.as_deref(), Some("parameters: n = '5'"));
}
