//! Record shapes after PL/pgSQL reassignment and next to `unknown` columns. Expected values and
//! SQLSTATEs were taken from PostgreSQL 18.6.
mod support;
use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

#[test]
fn record_variables_take_the_shape_of_each_assigned_value() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let t = Datum::Bool(true);
    let f = Datum::Bool(false);
    for (body, arg, want) in [
        ("a := row('a '::text); b := row('a'::text); RETURN a = b;", "row('q'::char(3))", &f),
        ("a := row(1, 'x'::text); RETURN a = a;", "row(1)", &t),
        ("SELECT 7, 'z'::text INTO a; RETURN a = a;", "row(1)", &t),
        ("FOR a IN SELECT 7, 'z'::text LOOP END LOOP; RETURN a = a;", "row(1)", &t),
        ("FOR a IN SELECT row(7, 'z'::text) LOOP END LOOP; RETURN a = a;", "row(1)", &t),
        ("a := row(1, 'x'::text); RETURN (SELECT max(a) = a);", "row(1)", &t),
        ("a := row(1, NULL::int); RETURN a = a;", "row(1)", &t),
    ] {
        execute(
            &mut s,
            &format!("CREATE OR REPLACE FUNCTION f(a anyelement, b anyelement) RETURNS bool LANGUAGE plpgsql AS $$ BEGIN {body} END $$"),
        );
        assert_eq!(rows(&mut s, &format!("SELECT f({arg}, {arg})")), vec![vec![want.clone()]], "{body}");
    }
    execute(
        &mut s,
        "CREATE FUNCTION v(a anyelement) RETURNS text LANGUAGE plpgsql AS \
         $$ DECLARE w a%TYPE; BEGIN w := row(1,2); a := row(3,'z'::text); RETURN (w = w)::text || (a = a)::text; END $$",
    );
    assert_eq!(rows(&mut s, "SELECT v(row('q'::char(3)))"), vec![vec![Datum::Text("truetrue".into())]]);
    execute(
        &mut s,
        "CREATE PROCEDURE p(INOUT a anyelement, INOUT ok bool) LANGUAGE plpgsql AS \
         $$ BEGIN a := row(1, 'x'::text); ok := a = a; END $$",
    );
    let out = rows(&mut s, "CALL p(row(1), NULL)");
    assert_eq!(out[0][1], t);
}

#[test]
fn unknown_columns_stay_incomparable_next_to_a_known_shape() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let known = "(SELECT row(1, NULL::int) r) l";
    let unknown = "(SELECT row(1,NULL) r) x";
    let mut cases = vec![
        (format!("SELECT l.r = x.r FROM {known}, {unknown}"), "42804"),
        (format!("SELECT x.r = l.r FROM {known}, {unknown}"), "42804"),
        (format!("SELECT l.r IS DISTINCT FROM x.r FROM {known}, {unknown}"), "42804"),
        (format!("SELECT x.r IS DISTINCT FROM l.r FROM {known}, {unknown}"), "42804"),
        (format!("SELECT l.r = x.r FROM (SELECT row(row(1,NULL::int)) r) l, (SELECT row(row(1,NULL)) r) x"), "42804"),
        (format!("SELECT x.r = x.r FROM {unknown}"), "42883"),
        (format!("SELECT x.r < x.r FROM {unknown}"), "42883"),
    ];
    for (tested, other) in [("row(1,NULL::int)", "row(1,NULL)"), ("row(1,NULL)", "row(1,NULL::int)")] {
        let from = format!("FROM (SELECT {tested} r) l");
        cases.push((format!("SELECT l.r = ANY(ARRAY[{other}]) {from}"), "42804"));
        cases.push((format!("SELECT l.r IN ({other}, {other}) {from}"), "42804"));
        cases.push((format!("SELECT l.r IN (SELECT {other}) {from}"), "42804"));
    }
    for (sql, code) in cases {
        let err = s.simple_query(&sql).expect_err(&sql);
        assert_eq!(err.sqlstate.code(), code, "{sql}: {}", err.message);
    }
}
