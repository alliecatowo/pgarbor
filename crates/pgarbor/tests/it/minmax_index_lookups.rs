//! `MIN` and `MAX` read the first row of an index also with a condition on the column and inside a correlated
//! sub-query. Expected values come from PostgreSQL 18.7.
use crate::support::{execute, session};
use pgarbor::{Database, Session, StatementResult};

fn lines(s: &mut Session, sql: &str) -> Vec<String> {
    let out = s.simple_query(sql).unwrap_or_else(|e| panic!("{sql}: {} {}", e.sqlstate.code(), e.message));
    match &out.last().expect("a statement").result {
        StatementResult::Rows { rows, .. } => rows.iter().map(|r| r[0].as_str().unwrap_or("NULL").to_string()).collect(),
        other => panic!("expected rows: {other:?}"),
    }
}

#[test]
fn an_index_answers_min_and_max_with_conditions() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE t (a int);
         INSERT INTO t SELECT g FROM generate_series(1, 10000) g;
         CREATE INDEX t_a ON t (a);
         CREATE TABLE o (f int);
         INSERT INTO o VALUES (0), (5000), (20000);
         ANALYZE t;
         ANALYZE o;",
    );
    let plan = lines(&mut s, "EXPLAIN (COSTS OFF) SELECT max(a) FROM t WHERE a > 42000");
    assert_eq!(plan[..2], ["Result".to_string(), "  InitPlan 1".to_string()], "{plan:?}");
    let plan = lines(&mut s, "EXPLAIN (COSTS OFF) SELECT f, (SELECT min(a) FROM t WHERE a > f) FROM o");
    assert!(plan.iter().any(|l| l.trim() == "InitPlan 1"), "{plan:?}");
    let values = lines(&mut s, "SELECT f || ':' || coalesce((SELECT min(a) FROM t WHERE a > f)::text, '-') FROM o ORDER BY f");
    assert_eq!(values, ["0:1", "5000:5001", "20000:-"]);
    // A plan with disabled nodes loses to one without, whatever it costs.
    execute(&mut s, "SET enable_indexscan = off");
    execute(&mut s, "SET enable_indexonlyscan = off");
    let plan = lines(&mut s, "EXPLAIN (COSTS OFF) SELECT min(a) FROM t");
    assert_eq!(plan[0], "Aggregate", "{plan:?}");
}

/// PostgreSQL 18.7: the predicate of a partial index guarantees the test, a constant is looked up like a column, and the
/// keys above name the init plan.
#[test]
fn lookups_over_a_partial_index_and_of_a_constant() {
    let db = pgarbor::Database::in_memory().unwrap();
    let mut s = db.session("main", pgarbor::SessionOptions::default()).unwrap();
    s.simple_query("CREATE TABLE pm (f1 int, f2 int)").unwrap();
    s.simple_query("CREATE INDEX pmi ON pm (f1) WHERE f1 IS NOT NULL").unwrap();
    s.simple_query("INSERT INTO pm SELECT i, i FROM generate_series(1, 1000) i").unwrap();
    s.simple_query("ANALYZE pm").unwrap();
    let mut plan = |sql: &str| {
        let out = s.simple_query(&format!("EXPLAIN (COSTS OFF) {sql}")).unwrap();
        let pgarbor::StatementResult::Rows { rows, .. } = &out[0].result else { panic!("expected rows") };
        rows.iter().map(|row| format!("{:?}", row[0])).collect::<Vec<_>>().join("\n")
    };
    let max = plan("SELECT max(f1) FROM pm ORDER BY max(f1) + 1");
    assert!(max.contains("Sort Key: (((InitPlan 1).col1 + 1))") && !max.contains("Index Cond"), "{max}");
    let constant = plan("SELECT max(100) FROM pm");
    assert!(constant.contains("One-Time Filter: (100 IS NOT NULL)") && constant.contains("Seq Scan on pm"), "{constant}");
}
