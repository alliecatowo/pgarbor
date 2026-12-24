//! Costs that EXPLAIN prints for tables without statistics, as PostgreSQL 18.6 prints them, and what follows
//! from them for the order of rows.
use pgarbor::{Database, Session, SessionOptions, StatementResult};
use pgarbor_types::Datum;

fn lines(s: &mut Session, sql: &str) -> Vec<String> {
    let out = s.simple_query(sql).unwrap_or_else(|e| panic!("{sql}: {} {}", e.sqlstate.code(), e.message));
    match &out.last().expect("a statement").result {
        StatementResult::Rows { rows, .. } => rows
            .iter()
            .map(|r| r.iter().map(|d| format!("{d:?}")).collect::<Vec<_>>().join("|"))
            .collect(),
        other => panic!("expected rows: {other:?}"),
    }
}

fn top(s: &mut Session, query: &str) -> String {
    let out = s.simple_query(&format!("EXPLAIN {query}")).unwrap_or_else(|e| panic!("{query}: {}", e.message));
    match &out.last().expect("a statement").result {
        StatementResult::Rows { rows, .. } => match &rows[0][0] {
            Datum::Text(line) => line.clone(),
            other => panic!("expected text: {other:?}"),
        },
        other => panic!("expected rows: {other:?}"),
    }
}

fn session(db: &Database) -> Session {
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query("CREATE TABLE t1(x text, y int); CREATE TABLE t3(a int, b int, c int, d text, e numeric)")
        .expect("tables");
    s
}

#[test]
fn costs_of_initplans_tuple_stores_and_set_returning_lists() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db);
    for (query, printed) in [
        ("SELECT (SELECT 1)", "Result  (cost=0.01..0.02 rows=1 width=4)"),
        ("WITH c AS MATERIALIZED (SELECT 1) SELECT * FROM c", "CTE Scan on c  (cost=0.01..0.03 rows=1 width=4)"),
        ("SELECT * FROM generate_series(1,1000) g WHERE g > 5", "Function Scan on generate_series g  (cost=0.00..12.50 rows=333 width=4)"),
        ("SELECT generate_series(1,a) FROM t3", "ProjectSet  (cost=0.00..3923.65 rows=780000 width=4)"),
        ("SELECT * FROM t1 JOIN t1 u ON t1.x = u.x", "Merge Join  (cost=176.34..303.67 rows=8064 width=72)"),
        ("SELECT random(), * FROM t3 ORDER BY a LIMIT 10", "Limit  (cost=34.66..34.81 rows=10 width=84)"),
    ] {
        assert_eq!(top(&mut s, query), printed, "{query}");
    }
}

#[test]
fn a_set_returning_sort_key_without_columns_is_sorted_by() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db);
    s.simple_query("INSERT INTO t1 VALUES ('a', 1), ('b', 2)").expect("rows");
    let got = lines(&mut s, "SELECT x, generate_series(1,2) g FROM t1 ORDER BY 2, 1");
    let want = lines(&mut s, "VALUES ('a'::text, 1), ('b', 1), ('a', 2), ('b', 2)");
    assert_eq!(got, want);
}

#[test]
fn a_volatile_column_is_computed_after_the_sort() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db);
    s.simple_query("INSERT INTO t1 VALUES ('c', 3), ('a', 1), ('b', 2); CREATE SEQUENCE q").expect("rows");
    let got = lines(&mut s, "SELECT y, nextval('q') FROM t1 ORDER BY y LIMIT 2");
    let want = lines(&mut s, "VALUES (1, 1::bigint), (2, 2)");
    assert_eq!(got, want);
}
