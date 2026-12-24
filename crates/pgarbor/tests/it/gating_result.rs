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
