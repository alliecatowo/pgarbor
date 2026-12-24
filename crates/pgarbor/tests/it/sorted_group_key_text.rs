//! EXPLAIN of a key that a `Sort` passes up to the aggregate.

/// PostgreSQL 18.7: an expression computed below the `Sort` is in parentheses in `Group Key`, a column is not.
#[test]
fn a_group_key_over_a_sort_is_parenthesized_when_computed_below() {
    let db = pgarbor::Database::in_memory().unwrap();
    let mut s = db.session("main", pgarbor::SessionOptions::default()).unwrap();
    s.simple_query("CREATE TABLE sg (a int, b int)").unwrap();
    s.simple_query("SET enable_hashagg = off").unwrap();
    let out = s.simple_query("EXPLAIN (COSTS OFF) SELECT coalesce(a, 1), b, count(*) FROM sg GROUP BY 1, b").unwrap();
    let pgarbor::StatementResult::Rows { rows, .. } = &out[0].result else { panic!("expected rows") };
    let plan = rows.iter().map(|row| format!("{:?}", row[0])).collect::<Vec<_>>().join("\n");
    assert!(plan.contains("Group Key: (COALESCE(a, 1)), b"), "{plan}");
}

/// PostgreSQL 18.7: the keys of grouping sets follow the same rule.
#[test]
fn the_keys_of_grouping_sets_follow_the_same_rule() {
    let db = pgarbor::Database::in_memory().unwrap();
    let mut s = db.session("main", pgarbor::SessionOptions::default()).unwrap();
    s.simple_query("CREATE TABLE sg (a int, b int)").unwrap();
    s.simple_query("SET enable_hashagg = off").unwrap();
    let out = s.simple_query("EXPLAIN (COSTS OFF) SELECT a + 1, count(*) FROM sg GROUP BY ROLLUP (a + 1)").unwrap();
    let pgarbor::StatementResult::Rows { rows, .. } = &out[0].result else { panic!("expected rows") };
    let plan = rows.iter().map(|row| format!("{:?}", row[0])).collect::<Vec<_>>().join("\n");
    assert!(plan.contains("Group Key: ((a + 1))"), "{plan}");
    let out = s.simple_query("EXPLAIN (COSTS OFF) SELECT a + 1, b * 2, count(*) FROM sg GROUP BY CUBE (a + 1, b * 2)").unwrap();
    let pgarbor::StatementResult::Rows { rows, .. } = &out[0].result else { panic!("expected rows") };
    let plan = rows.iter().map(|row| format!("{:?}", row[0])).collect::<Vec<_>>().join("\n");
    assert!(plan.contains("Sort Key: ((b * 2))"), "{plan}");
}
