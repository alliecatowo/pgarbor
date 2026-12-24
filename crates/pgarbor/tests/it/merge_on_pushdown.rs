//! A condition of MERGE's ON that reads one side filters that side's scan where the join keeps no row for failing
//! it, as PostgreSQL 18.7 plans it. A row security policy still runs before a leaky function there.

use crate::support::{execute, rows};
use pgarbor::{Database, Session};
use pgarbor_types::Datum;

fn plan(s: &mut Session, sql: &str) -> Vec<String> {
    let lines = rows(s, &format!("EXPLAIN (COSTS OFF) {sql}"));
    lines.into_iter().map(|r| match &r[0] {
        Datum::Text(t) => t.trim().to_string(),
        other => panic!("plan line is not text: {other:?}"),
    }).collect()
}

#[test]
fn on_conditions_of_one_side_filter_its_scan() {
    let db = Database::in_memory().expect("create");
    let mut s = crate::support::session(&db, "main");
    execute(&mut s, "CREATE TABLE t(a int, b int)");
    execute(&mut s, "CREATE TABLE src(a int)");
    let found = plan(&mut s, "MERGE INTO t USING src ON t.a = src.a AND t.a < 5 WHEN MATCHED THEN DELETE");
    assert!(found.contains(&"Filter: (a < 5)".to_string()) && !found.iter().any(|l| l.starts_with("Join Filter")), "{found:?}");
    // Every row of the source is kept, so a condition on it stays with the join.
    let found = plan(&mut s, "MERGE INTO t USING src ON t.a = src.a AND src.a < 5 WHEN NOT MATCHED THEN INSERT VALUES (1, 1)");
    assert!(found.contains(&"Join Filter: (src.a < 5)".to_string()), "{found:?}");
}

#[test]
fn a_leaky_function_in_on_never_sees_a_hidden_row() {
    let db = Database::in_memory().expect("create");
    let mut s = crate::support::session(&db, "main");
    for sql in [
        "CREATE ROLE bob",
        "CREATE TABLE t(a int, secret text)",
        "INSERT INTO t VALUES (1, 'visible'), (2, 'hidden')",
        "CREATE TABLE src(a int)",
        "INSERT INTO src VALUES (1), (2)",
        "ALTER TABLE t ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY p ON t USING (secret <> 'hidden')",
        "GRANT ALL ON t, src TO bob",
        "CREATE FUNCTION leak(text) RETURNS bool LANGUAGE plpgsql COST 0.0000001 AS \
         $$ BEGIN IF $1 = 'hidden' THEN RAISE EXCEPTION 'leaked'; END IF; RETURN true; END $$",
        "SET ROLE bob",
    ] {
        execute(&mut s, sql);
    }
    execute(&mut s, "MERGE INTO t USING src ON t.a = src.a AND leak(t.secret) WHEN MATCHED THEN UPDATE SET secret = t.secret");
    execute(&mut s, "MERGE INTO t USING src ON t.a = src.a AND t.secret > '' AND leak(t.secret) WHEN MATCHED THEN DELETE");
}
