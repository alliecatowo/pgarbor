//! A parenthesized `VALUES` list is a sub-query wherever an expression can stand: after a comma in a
//! target list, inside an expression's parentheses, and in a quantified comparison. A FROM list after a
//! comma stays a query slot. Expected values were taken from PostgreSQL 18.6.

use crate::support::{rows, session};
use pgarbor::Database;
use pgarbor_types::Datum;

#[test]
fn values_after_a_comma_in_a_target_list_is_a_scalar_sub_query() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    assert_eq!(rows(&mut s, "SELECT 1, (VALUES (2))"), [[Datum::Int4(1), Datum::Int4(2)]]);
    assert_eq!(rows(&mut s, "SELECT 1, ((VALUES (2)))"), [[Datum::Int4(1), Datum::Int4(2)]]);
    assert_eq!(rows(&mut s, "SELECT 1 = ANY((VALUES (1)))"), [[Datum::Bool(true)]]);
    assert_eq!(rows(&mut s, "SELECT 1 IN (1, (VALUES (2)))"), [[Datum::Bool(true)]]);
}

#[test]
fn a_comma_in_from_keeps_values_as_a_query_slot() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    assert_eq!(
        rows(&mut s, "SELECT a, b FROM (VALUES (1)) t(a), (VALUES (2)) v(b)"),
        [[Datum::Int4(1), Datum::Int4(2)]]
    );
}

#[test]
fn a_scalar_values_sub_query_with_two_rows_fails_at_run_time() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let e = s.simple_query("SELECT 1, (VALUES (2), (3))").unwrap_err();
    assert_eq!((e.sqlstate.code(), e.message.as_str()), ("21000", "more than one row returned by a subquery used as an expression"));
}
