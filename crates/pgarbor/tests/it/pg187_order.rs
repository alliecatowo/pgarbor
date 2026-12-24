//! Operator classes that compare differently from the type's own equality, and several sort keys on one
//! column. Expected results are PostgreSQL 18.7's (the reference of this unit).
use pgarbor::Database;
use pgarbor_types::Datum;
use crate::support::{rows, session};

#[test]
fn a_bpchar_index_on_a_text_column_finds_every_value_bpchar_equality_matches() {
    // 18.7: bpchar equality ignores trailing spaces, so 'foo  ' is found by the index of bpchar_ops.
    // text equality does not, so the same index must not answer `f1 = 'foo'`.
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    crate::support::execute(&mut s, "CREATE TABLE b55 (f1 text COLLATE \"C\")");
    crate::support::execute(&mut s, "INSERT INTO b55 VALUES ('foo'), ('foo  '), ('foo')");
    crate::support::execute(&mut s, "CREATE INDEX ON b55 (f1 bpchar_ops)");
    crate::support::execute(&mut s, "SET enable_seqscan = off");
    crate::support::execute(&mut s, "SET enable_bitmapscan = off");
    for (sql, count) in [
        ("SELECT count(*) FROM b55 WHERE f1::bpchar = 'foo'", 3),
        ("SELECT count(*) FROM b55 WHERE f1::bpchar = 'foo  '", 3),
        ("SELECT count(*) FROM b55 WHERE f1 = 'foo'", 2),
        ("SELECT count(*) FROM b55 WHERE f1 = 'foo  '", 1),
    ] {
        assert_eq!(rows(&mut s, sql), [[Datum::Int8(count)]], "{sql}");
    }
}

#[test]
fn a_unique_bpchar_index_on_a_text_column_rejects_values_bpchar_equality_matches() {
    // 18.7: 'a' and 'a  ' are equal under bpchar_ops, so the unique index refuses the second row.
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    crate::support::execute(&mut s, "CREATE TABLE u55 (f1 text)");
    crate::support::execute(&mut s, "CREATE UNIQUE INDEX ON u55 (f1 bpchar_ops)");
    crate::support::execute(&mut s, "INSERT INTO u55 VALUES ('a')");
    let error = s.simple_query("INSERT INTO u55 VALUES ('a  ')").expect_err("unique violation");
    assert_eq!(error.sqlstate.code(), "23505");
}

#[test]
fn a_distinct_aggregate_with_two_sort_keys_on_one_column_keeps_what_either_key_tells_apart() {
    // 18.7: `USING *<` tells -0 from 0 and `USING <` does not, so both values stay; the repeated
    // generate_series rows are the only repeats. 18.6 crashed on the first form and ignored the second sort key.
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    let v = "(values (row(-0.0::float8)), (row(0.0::float8))) v(r)";
    for (sql, expected) in [
        (format!("SELECT array_agg(DISTINCT r ORDER BY r USING <, r USING *<)::text FROM {v}, generate_series(1,2) i"), "{(0),(-0)}"),
        (format!("SELECT array_agg(r ORDER BY r USING <, r USING *<)::text FROM {v}, generate_series(1,2) i"), "{(0),(0),(-0),(-0)}"),
        (format!("SELECT array_agg(DISTINCT r ORDER BY r USING <, r USING *<)::text FROM {v}"), "{(0),(-0)}"),
        (format!("SELECT array_agg(DISTINCT r ORDER BY r USING <)::text FROM {v}"), "{(-0)}"),
    ] {
        assert_eq!(rows(&mut s, &sql), [[Datum::Text(expected.into())]], "{sql}");
    }
}
