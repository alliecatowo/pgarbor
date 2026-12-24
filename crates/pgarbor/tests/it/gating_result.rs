//! A condition that reads no relation is checked once above the joins, as PostgreSQL 18.6 shows it.
use pgarbor::{Database, SessionOptions, StatementResult};
use pgarbor_types::Datum;

#[test]
fn a_condition_on_no_relation_is_a_one_time_filter() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query("CREATE TABLE a(x int); CREATE TABLE b(x int); INSERT INTO a VALUES (1); INSERT INTO b VALUES (1)")
        .expect("setup");
    let mut plan = |sql: &str| {
        let out = s.simple_query(&format!("EXPLAIN (COSTS OFF) {sql}")).expect("explain");
        let StatementResult::Rows { rows, .. } = &out.last().expect("a statement").result else { panic!("expected rows") };
        rows.iter()
            .map(|r| match &r[0] {
                Datum::Text(line) => line.trim().to_string(),
                other => panic!("expected text, got {other:?}"),
            })
            .collect::<Vec<_>>()
    };
    for sql in ["SELECT * FROM a WHERE current_user IS NOT NULL", "SELECT * FROM a, b WHERE a.x = b.x AND current_user IS NOT NULL"] {
        let lines = plan(sql);
        assert_eq!(lines[..2], ["Result", "One-Time Filter: (CURRENT_USER IS NOT NULL)"], "{sql}: {lines:?}");
    }
    // No `Result` is stacked on the trivial one of a SELECT without FROM.
    let lines = plan("SELECT 1 WHERE current_user IS NOT NULL");
    assert_eq!(lines, ["Result", "One-Time Filter: (CURRENT_USER IS NOT NULL)"]);
}

/// PostgreSQL 18.6 keeps a condition on the lateral row as the filter of the member of a `UNION ALL` it is pushed into.
#[test]
fn a_lateral_condition_of_an_appendrel_member_is_its_filter() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query("CREATE TABLE i4(f1 int)").expect("setup");
    let out = s
        .simple_query(
            "EXPLAIN (COSTS OFF) SELECT * FROM i4, LATERAL (SELECT i4.f1 > 1 AS b FROM (SELECT random() ORDER BY 1) t1 \
             UNION ALL SELECT true) t2 WHERE b",
        )
        .expect("explain");
    let StatementResult::Rows { rows, .. } = &out.last().expect("a statement").result else { panic!("expected rows") };
    let lines: Vec<String> = rows.iter().map(|r| format!("{:?}", r[0])).collect();
    assert!(lines.iter().any(|l| l.contains("Filter: (i4.f1 > 1)")), "{lines:?}");
    assert!(!lines.iter().any(|l| l.contains("One-Time")), "{lines:?}");
}
