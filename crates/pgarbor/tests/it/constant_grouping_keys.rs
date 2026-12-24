//! A constant grouping key is NULL in the group of no rows wherever the query reads it. Expected values come from PostgreSQL 18.6.
use crate::support::{execute, session};
use pgarbor::{Database, Session, StatementResult};

/// The rows of the last statement, each written as a row.
fn rows(s: &mut Session, sql: &str) -> String {
    let out = s.simple_query(sql).unwrap_or_else(|e| panic!("{sql}: {} {}", e.sqlstate.code(), e.message));
    match &out.last().expect("a statement").result {
        StatementResult::Rows { rows, .. } => rows.iter().map(|r| r[0].as_str().unwrap_or("NULL").to_string()).collect::<Vec<_>>().join(" "),
        other => panic!("expected rows: {other:?}"),
    }
}

fn check(cases: &[(&str, &str)]) {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, TABLES);
    for (sql, expected) in cases {
        assert_eq!(rows(&mut s, sql), *expected, "{sql}");
    }
}

const TABLES: &str = "
    CREATE TABLE t (a int, b int); CREATE TABLE u (a int, b int); CREATE TABLE v (a int, b int); CREATE TABLE e (a int);
    INSERT INTO t VALUES (1, 1), (2, NULL), (3, 3), (4, 0);
    INSERT INTO u VALUES (1, NULL), (3, 5), (3, 1);
    INSERT INTO v VALUES (3, NULL), (4, 2);";

#[test]
fn having_reads_the_key_of_no_rows_as_null() {
    check(&[
        (
            "SELECT r::text FROM (SELECT 1 AS c, count(*) FROM e GROUP BY ROLLUP (1) HAVING 1 = 1) r",
            "",
        ),
        (
            "SELECT r::text FROM (SELECT 1 AS c, count(*) FROM e GROUP BY ROLLUP (1) HAVING 1 IS NULL) r",
            "(,0)",
        ),
        (
            "SELECT r::text FROM (SELECT 1 AS c, count(*) FROM t GROUP BY ROLLUP (1) HAVING 1 = 1 ORDER BY 1) r",
            "(1,4) (,4)",
        ),
    ]);
}

#[test]
fn targets_read_the_key_of_no_rows_as_null() {
    check(&[
        (
            "SELECT r::text FROM (SELECT 7 AS c, count(*), 1 + 7 FROM e GROUP BY ROLLUP (1)) r",
            "(,0,)",
        ),
        (
            "SELECT r::text FROM (SELECT 7 AS c, count(*), 1 + 7 FROM t GROUP BY ROLLUP (1) ORDER BY 1) r",
            "(7,4,8) (,4,8)",
        ),
        (
            "SELECT r::text FROM (SELECT 7 AS c, count(*), sum(7), (SELECT 7) FROM e GROUP BY ROLLUP (1)) r",
            "(,0,,7)",
        ),
        (
            "SELECT r::text FROM (SELECT ARRAY[1, 2] AS c, ARRAY[1, 2] || 3 FROM e GROUP BY ROLLUP (1)) r",
            "(,{3})",
        ),
    ]);
}
