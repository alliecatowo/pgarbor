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
    execute(&mut s, "CREATE VIEW v AS SELECT (a, b) < (SELECT 1, 2) AS x FROM t");
    assert_eq!(
        rows(&mut s, "SELECT pg_get_viewdef('v')"),
        text(" SELECT ((a, b) < ( SELECT 1,\n            2)) AS x\n   FROM t;")
    );
}

#[test]
fn a_parenthesized_sub_select_may_start_an_in_list() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (a int); INSERT INTO t VALUES (1), (2), (3)");
    for (condition, expected) in [
        ("a IN ((SELECT 1), (SELECT 2))", "1,2"),
        ("a NOT IN ((SELECT 1) + 1, 3)", "1"),
        ("a IN ((SELECT 1) UNION SELECT 3)", "1,3"),
        ("a IN ((SELECT 1) + 1)", "2"),
    ] {
        let query = format!("SELECT string_agg(a::text, ',' ORDER BY a) FROM t WHERE {condition}");
        assert_eq!(rows(&mut s, &query), vec![vec![Datum::Text(expected.into())]], "{query}");
    }
}

#[test]
fn a_correlated_in_is_a_semijoin() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE o (a int, b int); INSERT INTO o VALUES (1, 1), (2, 1), (3, 3), (null, 1);
         CREATE TABLE i (c int, d int); INSERT INTO i VALUES (1, 1), (1, 1), (2, 3), (3, 3), (null, 1)",
    );
    let query = "SELECT string_agg(a::text, ',' ORDER BY a) FROM o WHERE a IN (SELECT c FROM i WHERE i.d = o.b)";
    assert_eq!(rows(&mut s, query), vec![vec![Datum::Text("1,3".into())]]);
    let plan = rows(&mut s, &format!("EXPLAIN (COSTS OFF) {query}"));
    assert!(plan.iter().all(|line| !matches!(line.as_slice(), [Datum::Text(text)] if text.contains("SubPlan"))), "{plan:?}");
}
