//! `Group Key` is printed in the sequence the planner takes the keys in (PostgreSQL 18.7).

use pgarbor::{Database, SessionOptions, StatementResult};

#[test]
fn group_keys_are_printed_in_the_order_of_the_input() {
    let db = Database::in_memory().unwrap();
    let mut s = db.session("main", SessionOptions::default()).unwrap();
    for sql in [
        "CREATE TABLE btg (x int, y int)",
        "CREATE INDEX btg_x_y_idx ON btg (x, y)",
        "SET enable_hashagg = off",
        "SET enable_seqscan = off",
        "SET enable_bitmapscan = off",
    ] {
        s.simple_query(sql).unwrap();
    }
    let out = s.simple_query("EXPLAIN (COSTS OFF) SELECT count(*) FROM btg GROUP BY y, x").unwrap();
    let StatementResult::Rows { rows, .. } = &out[0].result else { panic!("expected rows") };
    let plan: Vec<String> = rows.iter().map(|row| format!("{:?}", row[0])).collect();
    assert!(plan.iter().any(|line| line.contains("Group Key: x, y")), "{plan:?}");
}
