mod support;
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
