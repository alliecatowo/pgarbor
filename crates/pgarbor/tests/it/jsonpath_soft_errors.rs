//! Which errors a jsonpath raises. Expected values were taken from PostgreSQL 18.6.
use crate::support;
use pgarbor::Database;
use pgarbor_types::Datum;
use support::{rows, session};

#[test]
fn lax_existence_and_wildcard_search_drop_the_errors_postgres_drops() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let got = rows(
        &mut s,
        "select jsonb_path_exists('{}', '-$'), jsonb_path_exists('[\"x\",1]', '-$'), \
         (select string_agg(x::text, ',') from jsonb_path_query('[[1,2],[3]]', '$.**.ceiling()', '{}', true) x), \
         jsonb_path_query_first('\"2024-03-05 10:11:12+03\"', '$.time_tz()')::text",
    );
    assert_eq!(
        got,
        vec![vec![
            Datum::Bool(false),
            Datum::Bool(true),
            Datum::Text("1,2,1,2,3,3".into()),
            Datum::Text("\"07:11:12+00:00\"".into()),
        ]]
    );
}

#[test]
fn xmltext_escapes_quotes() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let got = rows(&mut s, "select xmltext(E'a\"b''c<>&\\r')::text");
    assert_eq!(got, vec![vec![Datum::Text("a&quot;b'c&lt;&gt;&amp;&#13;".into())]]);
}

#[test]
fn distinct_aggregate_arguments_and_record_bases_take_their_types_as_postgres_does() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let got = rows(
        &mut s,
        "select jsonb_object_agg(distinct 'a', 'abc')::text, json_populate_record(row(1,2), '{\"f2\": 7}')::text",
    );
    assert_eq!(got, vec![vec![Datum::Text("{\"a\": \"abc\"}".into()), Datum::Text("(1,7)".into())]]);
}
