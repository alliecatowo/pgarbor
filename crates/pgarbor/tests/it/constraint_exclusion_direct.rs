//! `constraint_exclusion = on` also proves a directly queried table empty, VIRTUAL columns included. Expected
//! plans come from PostgreSQL 18.7.
use crate::support::{execute, session};
use pgarbor::{Database, StatementResult};

#[test]
fn a_directly_queried_table_is_excluded_by_its_constraints() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE g (a int, b int GENERATED ALWAYS AS (a * 2) VIRTUAL NOT NULL, CHECK (b > 10))");
    execute(&mut s, "SET constraint_exclusion = on");
    for condition in ["b < 10", "b IS NULL"] {
        let out = s.simple_query(&format!("EXPLAIN (COSTS OFF) SELECT * FROM g WHERE {condition}")).expect(condition);
        let StatementResult::Rows { rows, .. } = &out[0].result else { panic!("rows") };
        let plan: Vec<_> = rows.iter().map(|r| r[0].as_str().unwrap_or("")).collect();
        assert_eq!(plan, ["Result", "  One-Time Filter: false"], "{condition}");
    }
}
