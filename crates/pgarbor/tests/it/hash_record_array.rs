//! `hash_record` over records with array fields. Expected values were taken from PostgreSQL 18.
use crate::support;
use pgarbor::Database;
use pgarbor_types::Datum;
use support::{rows, session};

#[test]
fn record_hash_combines_array_field_hashes() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    assert_eq!(
        rows(
            &mut s,
            "SELECT hash_record(row(1, ARRAY[1,2])), hash_record(row(ARRAY['a','b']::text[])), \
             hash_record_extended(row(1, ARRAY[1,2]), 7)"
        ),
        vec![vec![Datum::Int4(-1015118933), Datum::Int4(-1103066928), Datum::Int8(-6788253093085295323)]]
    );
}

#[test]
fn unhashable_array_fields_are_reported_as_pg_does() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for (sql, ty) in [
        ("SELECT hash_record(row(ARRAY[row(1,2)]))", "record[]"),
        ("SELECT hash_record(row(ARRAY['{}'::json]))", "json[]"),
    ] {
        let err = s.simple_query(sql).unwrap_err();
        assert_eq!(err.sqlstate.code(), "42883", "{sql}");
        assert_eq!(err.message, format!("could not identify a hash function for type {ty}"));
    }
}

#[test]
fn negative_bit_length_is_a_typmod_error() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for sql in ["CREATE TABLE b (a bit(-1))", "SELECT '1'::bit varying(-2)"] {
        let err = s.simple_query(sql).unwrap_err();
        assert_eq!(err.sqlstate.code(), "22023", "{sql}");
    }
}

#[test]
fn a_negative_argument_of_a_qualified_bit_function_stays_negative() {
    let db = Database::in_memory().expect("database");
    let mut s = db.session("main", Default::default()).expect("session");
    s.simple_query("CREATE FUNCTION public.bit(integer) RETURNS int LANGUAGE sql AS 'SELECT $1'").expect("function");
    s.simple_query("DO $$ BEGIN ASSERT public.bit(-1) = -1, 'argument changed'; END $$").expect("call");
    for sql in ["SELECT '1'::pg_catalog.bit(-1)", "CREATE TABLE q (a pg_catalog.varbit(-1))"] {
        let err = s.simple_query(sql).expect_err(sql);
        assert_eq!(err.sqlstate.code(), "22023", "{sql}");
    }
}

#[test]
fn a_typed_literal_beside_a_qualified_bit_call_leaves_the_argument_alone() {
    let db = Database::in_memory().expect("database");
    let mut s = db.session("main", Default::default()).expect("session");
    s.simple_query("CREATE FUNCTION public.bit(integer) RETURNS int LANGUAGE sql AS 'SELECT $1'").expect("function");
    s.simple_query("CREATE TYPE public.mood AS ENUM ('ok')").expect("type");
    let out = s.simple_query("SELECT public.bit(-1), (mood 'ok')::text").expect("call and literal");
    let pgarbor::StatementResult::Rows { rows, .. } = &out[0].result else { panic!("rows expected") };
    assert_eq!(rows[0], [pgarbor::Datum::Int4(-1), pgarbor::Datum::Text("ok".into())]);
    s.simple_query("CREATE TABLE q (x int)").expect("table");
    for sql in [
        "SELECT public.bit(-1), '1'::pg_catalog.bit(-1)",
        "SELECT CAST('1' AS pg_catalog.bit(-1))",
        "CREATE TABLE r (x int, \"A\" pg_catalog.varbit(-1))",
        "ALTER TABLE q ADD COLUMN value pg_catalog.bit(-1)",
        "ALTER TABLE q ALTER x TYPE pg_catalog.bit(-1)",
    ] {
        let err = s.simple_query(sql).expect_err(sql);
        assert_eq!(err.sqlstate.code(), "22023", "{sql}");
    }
}
