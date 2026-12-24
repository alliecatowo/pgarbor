//! Partition pruning, partitionwise aggregation and the statements around them, with PostgreSQL 18's values.
use pgarbor::{Database, Session, SessionOptions, StatementResult};

fn session(db: &Database) -> Session {
    db.session("main", SessionOptions::default()).expect("session")
}

/// The rows of the last statement, columns joined by `|`, or the error.
fn run(s: &mut Session, sql: &str) -> Result<Vec<String>, String> {
    let outputs = s.simple_query(sql).map_err(|e| format!("{} {}", e.sqlstate.code(), e.message))?;
    Ok(match outputs.into_iter().last().map(|o| o.result) {
        Some(StatementResult::Rows { rows, .. }) => rows
            .iter()
            .map(|r| r.iter().map(|d| d.as_str().map_or_else(|| format!("{d:?}"), str::to_string)).collect::<Vec<_>>().join("|"))
            .collect(),
        _ => Vec::new(),
    })
}

fn ok(s: &mut Session, sql: &str) -> Vec<String> {
    run(s, sql).unwrap_or_else(|e| panic!("{sql}: {e}"))
}

#[test]
fn any_of_no_values_reads_no_partition() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db);
    ok(&mut s, "CREATE TABLE l (k int) PARTITION BY LIST (k); CREATE TABLE l1 PARTITION OF l FOR VALUES IN (1)");
    ok(&mut s, "CREATE TABLE l2 PARTITION OF l FOR VALUES IN (2)");
    let none = ["Result", "  One-Time Filter: false"];
    assert_eq!(ok(&mut s, "EXPLAIN (COSTS OFF) SELECT * FROM l WHERE k = ANY ('{}'::int[])"), none);
    assert_eq!(ok(&mut s, "EXPLAIN (COSTS OFF) SELECT * FROM l WHERE k = ALL ('{}'::int[])").len(), 5);
}
