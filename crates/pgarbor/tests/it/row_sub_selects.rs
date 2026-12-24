//! A row compared with, or assigned from, a sub-select runs it once per row of the query around it, however many
//! columns it reads. Results are those of PostgreSQL 18.6.
use crate::support::{execute, rows, session};
use pgarbor::Database;
use pgarbor_types::Datum;

#[test]
fn a_row_sub_select_runs_once_per_row() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (a int, b int); INSERT INTO t VALUES (1, 2), (3, 4); CREATE SEQUENCE s");
    let text = |v: &str| vec![vec![Datum::Text(v.into())]];
    for (query, expected) in [
        // Uncorrelated: once for the statement.
        ("SELECT string_agg(((a, b) = (SELECT nextval('s'), nextval('s')))::text, ',') FROM t", "true,false"),
        ("SELECT currval('s')::text", "2"),
        // Correlated: once for each row.
        ("SELECT string_agg(((a, b) < (SELECT nextval('s'), nextval('s') FROM t i WHERE i.a = t.a))::text, ',') FROM t", "true,true"),
        ("SELECT currval('s')::text", "6"),
        ("WITH u AS (UPDATE t SET (b, a) = (SELECT nextval('s')::int, nextval('s')::int FROM t i WHERE i.a = t.a) RETURNING *) SELECT string_agg(u::text, ' ') FROM u", "(8,7) (10,9)"),
        ("SELECT currval('s')::text", "10"),
    ] {
        assert_eq!(rows(&mut s, query), text(expected), "{query}");
    }
}
