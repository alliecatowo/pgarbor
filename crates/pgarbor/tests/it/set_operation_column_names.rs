//! EXPLAIN of columns above a set operation whose members read no table.

/// PostgreSQL 18.7 has a range table entry for each member, so it qualifies the column in `Sort Key`.
#[test]
fn a_column_above_a_set_operation_is_qualified() {
    let db = pgarbor::Database::in_memory().unwrap();
    let mut s = db.session("main", pgarbor::SessionOptions::default()).unwrap();
    let sql = "EXPLAIN (COSTS OFF) SELECT * FROM (SELECT 1 AS t, generate_series(1,10) AS x UNION SELECT 2, 4) ss \
               WHERE x < 4 ORDER BY x";
    let out = s.simple_query(sql).unwrap();
    let pgarbor::StatementResult::Rows { rows, .. } = &out[0].result else { panic!("expected rows") };
    let plan = rows.iter().map(|row| format!("{:?}", row[0])).collect::<Vec<_>>().join("\n");
    assert!(plan.contains("Sort Key: ss.x"), "{plan}");
}
