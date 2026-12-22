//! Grouping keys of records after PL/pgSQL reassignment. Expected values were taken from
//! PostgreSQL 18.6.
mod support;
use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

#[test]
fn record_variables_take_the_shape_of_each_assigned_value() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let distinct = |values: &str| format!("(SELECT count(*) FROM (SELECT DISTINCT x FROM (VALUES {values}) v(x)) u)");
    for (body, arg, values, want) in [
        ("a := row('a '::text); b := row('a'::text);", "row('q'::char(3))", "(a), (b)", 2),
        ("a := row(1, 'x'::text);", "row(1)", "(a), (a)", 1),
        ("SELECT 7, 'z'::text INTO a;", "row(1)", "(a), (a)", 1),
        ("FOR a IN SELECT 7, 'z'::text LOOP END LOOP;", "row(1)", "(a), (a)", 1),
        ("a := row(1, NULL::int);", "row(1)", "(a), (a)", 1),
    ] {
        execute(
            &mut s,
            &format!(
                "CREATE OR REPLACE FUNCTION f(a anyelement, b anyelement) RETURNS bigint LANGUAGE plpgsql AS \
                 $$ BEGIN {body} RETURN {}; END $$",
                distinct(values)
            ),
        );
        assert_eq!(rows(&mut s, &format!("SELECT f({arg}, {arg})")), vec![vec![Datum::Int8(want)]], "{body}");
    }
}
