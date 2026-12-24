//! Comparing two composites of different types compares each column with its own side's type, and checks
//! the types before NULLs decide. Expected values were taken from PostgreSQL 18.
use crate::support;
use pgarbor::Database;
use support::{execute, session};

#[test]
fn composites_with_different_column_types_are_rejected_before_nulls_decide() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE mix_it AS (a int, b text)");
    execute(&mut s, "CREATE TYPE mix_tt AS (a text, b text)");
    execute(&mut s, "CREATE TYPE mix_it2 AS (a int, b text)");
    for (query, message) in [
        ("SELECT ROW(1,'x')::mix_it < ROW(NULL::text,'y')::mix_tt", "integer and text"),
        ("SELECT ROW(NULL::text,'y')::mix_tt < ROW(1,'x')::mix_it", "text and integer"),
        ("SELECT ROW(1,'x')::mix_it = ROW(NULL::text,'y')::mix_tt", "integer and text"),
        ("SELECT ROW(NULL::int,'x')::mix_it < ROW(NULL::text,'y')::mix_tt", "integer and text"),
        ("SELECT ROW(NULL::int,'x')::mix_it = ROW(NULL::text,'y')::mix_tt", "integer and text"),
    ] {
        let text = s.simple_query(query).expect_err(query).message;
        assert_eq!(text, format!("cannot compare dissimilar column types {message} at record column 1"), "{query}");
    }
}

#[test]
fn composites_with_the_same_column_types_compare_by_value() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE mix_it AS (a int, b text)");
    execute(&mut s, "CREATE TYPE mix_it2 AS (a int, b text)");
    let rows = |s: &mut pgarbor::Session, q: &str| support::rows(s, q)[0][0].clone();
    // PostgreSQL: f, t, t, f
    assert_eq!(rows(&mut s, "SELECT ROW(1,NULL::text)::mix_it < ROW(1,'x')::mix_it2"), pgarbor_types::Datum::Bool(false));
    assert_eq!(rows(&mut s, "SELECT ROW(1,'x')::mix_it = ROW(1,'x')::mix_it2"), pgarbor_types::Datum::Bool(true));
    assert_eq!(rows(&mut s, "SELECT ROW(NULL::int,'x')::mix_it = ROW(NULL::int,'x')::mix_it2"), pgarbor_types::Datum::Bool(true));
    assert_eq!(rows(&mut s, "SELECT ROW(2,'x')::mix_it > ROW(NULL::int,'x')::mix_it2"), pgarbor_types::Datum::Bool(false));
}
