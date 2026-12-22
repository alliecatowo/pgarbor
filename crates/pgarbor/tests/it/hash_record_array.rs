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
