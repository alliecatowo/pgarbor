//! EXPLAIN of grouping keys that a unique index does or does not make redundant.

/// PostgreSQL 18.7: `record_image_ops` tells apart records that GROUP BY calls equal, so `b` stays a key.
#[test]
fn a_record_image_index_leaves_the_other_keys() {
    let db = pgarbor::Database::in_memory().unwrap();
    let mut s = db.session("main", pgarbor::SessionOptions::default()).unwrap();
    s.simple_query("CREATE TYPE gk_r AS (x numeric)").unwrap();
    s.simple_query("CREATE TABLE gk (a gk_r NOT NULL, b text)").unwrap();
    s.simple_query("CREATE UNIQUE INDEX ON gk (a record_image_ops)").unwrap();
    let out = s.simple_query("EXPLAIN (COSTS OFF) SELECT a, b FROM gk GROUP BY a, b").unwrap();
    let pgarbor::StatementResult::Rows { rows, .. } = &out[0].result else { panic!("expected rows") };
    let plan = rows.iter().map(|row| format!("{:?}", row[0])).collect::<Vec<_>>().join("\n");
    assert!(plan.contains("Group Key: a, b"), "{plan}");
}
