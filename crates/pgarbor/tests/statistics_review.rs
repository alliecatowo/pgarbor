mod support;

use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

#[test]
fn extended_statistics_require_the_privileges_of_the_table_owner() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE samples (a int, b int)");
    execute(&mut s, "INSERT INTO samples VALUES (1, 1), (2, 2), (3, 3)");
    execute(&mut s, "CREATE STATISTICS samples_cols ON a, b FROM samples");
    execute(&mut s, "CREATE STATISTICS samples_expr ON (a + 1) FROM samples");
    execute(&mut s, "ANALYZE samples");
    execute(&mut s, "CREATE ROLE reader");
    execute(&mut s, "GRANT SELECT ON samples TO reader");
    let count = "SELECT count(*) FROM pg_stats_ext WHERE tablename = 'samples'";
    let expr_count = "SELECT count(*) FROM pg_stats_ext_exprs WHERE tablename = 'samples'";
    assert_eq!(rows(&mut s, count), vec![vec![Datum::Int8(2)]]);
    assert_eq!(rows(&mut s, expr_count), vec![vec![Datum::Int8(1)]]);
    execute(&mut s, "SET ROLE reader");
    assert_eq!(rows(&mut s, count), vec![vec![Datum::Int8(0)]]);
    assert_eq!(rows(&mut s, expr_count), vec![vec![Datum::Int8(0)]]);
}

#[test]
fn vacuum_and_analyze_schedule_ordinary_inheritance_children() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE p(a int)");
    execute(&mut s, "CREATE TABLE c() INHERITS (p)");
    execute(&mut s, "INSERT INTO c VALUES (1), (2)");
    execute(&mut s, "VACUUM p");
    assert_eq!(rows(&mut s, "SELECT reltuples FROM pg_class WHERE relname = 'c'"), vec![vec![Datum::Float4(2.0)]]);
    execute(&mut s, "ANALYZE p");
    assert_eq!(rows(&mut s, "SELECT count(*) FROM pg_stats WHERE tablename = 'c'"), vec![vec![Datum::Int8(1)]]);
    assert_eq!(rows(&mut s, "SELECT count(*) FROM pg_stats WHERE tablename = 'p' AND inherited"), vec![vec![Datum::Int8(1)]]);
}

#[test]
fn vacuum_does_not_reevaluate_expression_indexes() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t(a int)");
    execute(&mut s, "INSERT INTO t VALUES (1), (2)");
    execute(&mut s, "CREATE FUNCTION f(i int) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT i'");
    execute(&mut s, "CREATE INDEX idx ON t(f(a)) WHERE f(a) > 0");
    execute(&mut s, "CREATE OR REPLACE FUNCTION f(i int) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT i / (i - i)'");
    execute(&mut s, "VACUUM t");
    assert_eq!(rows(&mut s, "SELECT reltuples FROM pg_class WHERE relname = 'idx'"), vec![vec![Datum::Float4(2.0)]]);
    assert_eq!(s.simple_query("ANALYZE t").unwrap_err().sqlstate.code(), "22012");
}

#[test]
fn index_expression_statistics_use_the_default_target() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE target (a int)");
    execute(&mut s, "INSERT INTO target VALUES (0), (1), (0), (1), (0), (1), (0), (1)");
    execute(&mut s, "CREATE INDEX target_expr ON target((a + 1))");
    execute(&mut s, "SET default_statistics_target = 1");
    execute(&mut s, "ANALYZE target");
    let sql = "SELECT most_common_vals::text FROM pg_stats WHERE tablename = 'target_expr'";
    assert_eq!(rows(&mut s, sql), vec![vec![Datum::text("{1}")]]);
}
