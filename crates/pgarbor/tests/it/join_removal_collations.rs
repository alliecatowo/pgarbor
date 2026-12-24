//! A left join is removed only when the unique key and the join compare under agreeing collations. The expected
//! values were taken from PostgreSQL 18.6.
use crate::support::{execute, rows, session};
use pgarbor::Database;
use pgarbor_types::Datum;

const SETUP: &str = "
    CREATE COLLATION ci (provider = icu, locale = 'und-u-ks-level2', deterministic = false);
    CREATE TABLE l(a text COLLATE \"C\");
    CREATE TABLE r(k text COLLATE \"C\" PRIMARY KEY);
    INSERT INTO r VALUES ('a'), ('A');
    INSERT INTO l VALUES ('a')";

/// The values of the one text column that a query returns, one per row.
fn column(sql: &str) -> Vec<String> {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, SETUP);
    rows(&mut s, sql)
        .into_iter()
        .map(|row| match row.as_slice() {
            [Datum::Text(t)] => t.clone(),
            other => panic!("{sql}: {other:?}"),
        })
        .collect()
}

#[test]
fn a_case_insensitive_join_on_a_case_sensitive_key_keeps_both_matches() {
    assert_eq!(column("SELECT l.a FROM l LEFT JOIN r ON l.a = r.k COLLATE ci"), ["a", "a"]);
}

#[test]
fn a_sub_query_keeps_the_collation_of_the_join() {
    assert_eq!(column("SELECT l.a FROM l LEFT JOIN (SELECT k FROM r) s ON l.a = s.k COLLATE ci"), ["a", "a"]);
}

#[test]
fn the_default_collation_matches_one_row() {
    assert_eq!(column("SELECT l.a FROM l LEFT JOIN r ON l.a = r.k"), ["a"]);
}
