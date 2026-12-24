//! Grouping sets and ordered aggregates. Plans checked against PostgreSQL 18.6.
use pgarbor::{Database, Session, SessionOptions, StatementResult};
use pgarbor_types::Datum;

fn rows(s: &mut Session, sql: &str) -> Vec<Vec<Datum>> {
    let out = s.simple_query(sql).unwrap_or_else(|e| panic!("{sql}: {} {}", e.sqlstate.code(), e.message));
    match &out.last().expect("a statement").result {
        StatementResult::Rows { rows, .. } => rows.clone(),
        other => panic!("expected rows: {other:?}"),
    }
}

fn plan(s: &mut Session, query: &str) -> String {
    rows(s, &format!("EXPLAIN (COSTS OFF) {query}"))
        .iter()
        .map(|r| match &r[0] {
            Datum::Text(line) => line.trim().to_string(),
            other => panic!("expected text: {other:?}"),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// PostgreSQL 18.6 with `enable_hashagg` off, on the same data: the rollups, their sorts, and the order of the rows.
#[test]
fn grouping_sets_are_planned_as_rollups() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query(
        "CREATE TABLE t(a int, b int, c int);
         INSERT INTO t VALUES (1, 1, 10), (1, 2, 20), (2, 1, 30);
         SET enable_hashagg = off",
    )
    .expect("setup");
    let query = "SELECT a, b, sum(c) FROM t GROUP BY CUBE(a, b)";
    assert_eq!(
        plan(&mut s, query),
        "GroupAggregate\nGroup Key: a, b\nGroup Key: a\nGroup Key: ()\nSort Key: b\nGroup Key: b\n->  Sort\n\
         Sort Key: a, b\n->  Seq Scan on t"
    );
    let got: Vec<String> = rows(&mut s, query).iter().map(|r| format!("{:?}", r[0..2].to_vec())).collect();
    assert_eq!(got.len(), 8);
    assert!(got[0].contains("Int4(1), Int4(1)"), "{got:?}");

    // The input is sorted once for the aggregate that needs it.
    assert_eq!(
        plan(&mut s, "SELECT count(DISTINCT b), array_agg(c ORDER BY b, c) FROM t"),
        "Aggregate\n->  Sort\nSort Key: b, c\n->  Seq Scan on t"
    );
}
