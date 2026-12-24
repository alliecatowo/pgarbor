//! A null test that the NOT NULL constraint of one member of an inheritance tree decides is not evaluated on that
//! member. Expected plans come from PostgreSQL 18.7.
use crate::support::{execute, session};
use pgarbor::{Database, StatementResult};

#[test]
fn a_member_with_not_null_does_not_test_for_it() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE par (a int)");
    execute(&mut s, "CREATE TABLE ch (a int NOT NULL) INHERITS (par)");
    let out = s.simple_query("EXPLAIN (COSTS OFF) SELECT * FROM par WHERE a IS NOT NULL").expect("explain");
    let StatementResult::Rows { rows, .. } = &out[0].result else { panic!("rows") };
    let plan: Vec<_> = rows.iter().map(|r| r[0].as_str().unwrap_or("")).collect();
    assert_eq!(plan, ["Append", "  ->  Seq Scan on par par_1", "        Filter: (a IS NOT NULL)", "  ->  Seq Scan on ch par_2"]);
}
