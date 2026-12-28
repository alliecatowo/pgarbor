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
        let text = s.simple_query(query).expect_err(query).message.clone();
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

#[test]
fn single_item_in_over_a_composite_compares_fields_like_postgres() {
    // A composite cast of a row constructor is a RowExpr to PostgreSQL's IN, so its NULL fields make the
    // result NULL; the same values under `=` are compared with record equality. PostgreSQL 18: NULL, NULL, t, t, f
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE in_ct1 AS (a int, b text)");
    let rows = |s: &mut pgarbor::Session, q: &str| support::rows(s, q)[0][0].clone();
    assert_eq!(rows(&mut s, "SELECT ROW(1,NULL)::in_ct1 IN (ROW(1,NULL)::in_ct1)"), pgarbor_types::Datum::Null);
    assert_eq!(rows(&mut s, "SELECT ROW(1,'a')::in_ct1 IN (ROW(1,NULL)::in_ct1)"), pgarbor_types::Datum::Null);
    assert_eq!(rows(&mut s, "SELECT ROW(1,NULL)::in_ct1 = ROW(1,NULL)::in_ct1"), pgarbor_types::Datum::Bool(true));
    assert_eq!(rows(&mut s, "SELECT ROW(1,NULL)::in_ct1 IN (ROW(1,NULL)::in_ct1, ROW(2,NULL)::in_ct1)"), pgarbor_types::Datum::Bool(true));
    assert_eq!(rows(&mut s, "SELECT ROW(2,'a')::in_ct1 IN (ROW(1,'a')::in_ct1)"), pgarbor_types::Datum::Bool(false));
}

#[test]
fn is_distinct_over_a_composite_compares_fields_like_postgres() {
    // A composite cast of a row constructor is a RowExpr to PostgreSQL's IS DISTINCT FROM, compared field by field;
    // two composites of different column types fail on the first column's operator. PostgreSQL 18: f, t, t, t, f, f
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE dx_ct1 AS (a int, b text)");
    execute(&mut s, "CREATE TYPE dx_ct2 AS (a text, b int)");
    let rows = |s: &mut pgarbor::Session, q: &str| support::rows(s, q)[0][0].clone();
    assert_eq!(rows(&mut s, "SELECT ROW(1,NULL)::dx_ct1 IS DISTINCT FROM ROW(1,NULL)::dx_ct1"), pgarbor_types::Datum::Bool(false));
    assert_eq!(rows(&mut s, "SELECT ROW(1,'a')::dx_ct1 IS DISTINCT FROM ROW(1,NULL)::dx_ct1"), pgarbor_types::Datum::Bool(true));
    assert_eq!(rows(&mut s, "SELECT ROW(1,NULL)::dx_ct1 IS NOT DISTINCT FROM ROW(1,NULL)::dx_ct1"), pgarbor_types::Datum::Bool(true));
    assert_eq!(rows(&mut s, "SELECT ROW(1,NULL)::dx_ct1 IS DISTINCT FROM ROW(2,NULL)::dx_ct1"), pgarbor_types::Datum::Bool(true));
    assert_eq!(rows(&mut s, "SELECT ROW(1,'a')::dx_ct1 IS DISTINCT FROM ROW(1,'a')::dx_ct1"), pgarbor_types::Datum::Bool(false));
    assert_eq!(rows(&mut s, "SELECT ROW(1,NULL) IS DISTINCT FROM ROW(1,NULL)::dx_ct1"), pgarbor_types::Datum::Bool(false));
    let message = s.simple_query("SELECT ROW(1,NULL)::dx_ct1 IS DISTINCT FROM ROW(1,NULL)::dx_ct2").expect_err("types").message.clone();
    assert_eq!(message, "operator does not exist: integer = text");
}
