//! `ARRAY[..]::T[]` coerces each element to `T` on its own. Expected values were taken from
//! PostgreSQL 18.6.
use crate::support;
use pgarbor::Database;
use pgarbor_types::Datum;
use support::{rows, session};

#[test]
fn cast_reaches_every_element_of_an_array_constructor() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let got = rows(
        &mut s,
        "select (ARRAY[[1,2],[NULL,NULL]]::int[])::text, (ARRAY[[NULL,NULL],[1,2]]::int[])::text, \
         (ARRAY[1,'a'::text]::text[])::text, (ARRAY['abcdef','a']::varchar(3)[])::text",
    );
    let text = |t: &str| Datum::Text(t.into());
    assert_eq!(got, vec![vec![text("{{1,2},{NULL,NULL}}"), text("{{NULL,NULL},{1,2}}"), text("{1,a}"), text("{abc,a}")]]);
}

#[test]
fn binary_coercible_array_cast_changes_the_element_type() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let got = rows(
        &mut s,
        "select '{a}' = ARRAY['a']::varchar[], ('{a}'::text[])::varchar[] = '{a}'::varchar[], \
         (ARRAY['a']::varchar[] || array['b']::varchar(5)[])::text",
    );
    assert_eq!(got, vec![vec![Datum::Bool(true), Datum::Bool(true), Datum::Text("{a,b}".into())]]);
}

#[test]
fn websearch_reads_or_after_operator_punctuation() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let got = rows(
        &mut s,
        "select websearch_to_tsquery('cat & or dog')::text, websearch_to_tsquery('simple', 'cat <or dog')::text, \
         websearch_to_tsquery('simple', 'cat & or')::text",
    );
    let text = |t: &str| Datum::Text(t.into());
    assert_eq!(got, vec![vec![text("'cat' | 'dog'"), text("'cat' | 'dog'"), text("'cat' & 'or'")]]);
}
