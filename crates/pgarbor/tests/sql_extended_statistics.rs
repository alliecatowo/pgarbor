//! Extended statistics in row estimates, and index bounds from a pattern on a `name` column.
//! Estimates and plans as PostgreSQL 18.6 makes them.
use pgarbor::{Database, Session, SessionOptions, StatementResult};
use pgarbor_types::Datum;

fn plan(s: &mut Session, sql: &str) -> Vec<String> {
    let out = s.simple_query(sql).unwrap_or_else(|e| panic!("{sql}: {} {}", e.sqlstate.code(), e.message));
    match &out.last().expect("a statement").result {
        StatementResult::Rows { rows, .. } => rows
            .iter()
            .map(|r| match &r[0] {
                Datum::Text(line) => line.trim().to_string(),
                other => panic!("expected text: {other:?}"),
            })
            .collect(),
        other => panic!("expected rows: {other:?}"),
    }
}

#[test]
fn statistics_objects_shape_row_estimates() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query(
        "CREATE TABLE f(a int, b text, c int);
         INSERT INTO f SELECT mod(i,101), mod(i,51), mod(i,11) FROM generate_series(1,5000) i;
         CREATE STATISTICS s (dependencies) ON (a*2), upper(b), (c+1) FROM f;
         ANALYZE f",
    )
    .expect("setup");
    for (condition, rows) in [
        ("(a*2) < ANY (ARRAY[2,102])", 2609),
        ("(a*2) < ANY (ARRAY[2,102]) AND upper(b) > '1'", 2506),
        ("(a*2) = 2", 50),
    ] {
        let found = plan(&mut s, &format!("EXPLAIN SELECT * FROM f WHERE {condition}"));
        assert!(found[0].contains(&format!("rows={rows} ")), "{condition}: {found:?}");
    }
}

#[test]
fn a_pattern_bounds_a_name_key() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query(
        "CREATE TABLE t(a name, b int);
         INSERT INTO t SELECT 'n'||(i%500), i FROM generate_series(1,20000) i;
         CREATE INDEX ti ON t(a,b)",
    )
    .expect("setup");
    s.simple_query("VACUUM ANALYZE t").expect("vacuum");
    s.simple_query(
        "SET enable_seqscan = off; SET enable_bitmapscan = off",
    )
    .expect("setup");
    let found = plan(&mut s, "EXPLAIN (COSTS OFF) SELECT a FROM t WHERE a LIKE 'n1%x'");
    assert_eq!(found[1], "Index Cond: ((a >= 'n1'::text) AND (a < 'n2'::text))", "{found:?}");
}
