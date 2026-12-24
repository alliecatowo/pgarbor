//! An UPDATE or DELETE whose conditions contradict the table's constraints reads a dummy relation, as PostgreSQL
//! 18.7 plans it, and changes nothing.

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
fn contradicted_constraints_give_a_dummy_input() {
    let db = Database::in_memory().expect("create");
    let mut s = crate::support::session(&db, "main");
    execute(&mut s, "CREATE TABLE ch(a int CHECK (a < 5))");
    execute(&mut s, "INSERT INTO ch VALUES (1)");
    execute(&mut s, "SET constraint_exclusion = on");
    for sql in ["UPDATE ch SET a = 1 WHERE a = 7", "DELETE FROM ch WHERE a = 7", "DELETE FROM ch WHERE false RETURNING *"] {
        let found = plan(&mut s, sql);
        assert_eq!(found[found.len() - 2..], ["->  Result".to_string(), "One-Time Filter: false".to_string()], "{sql}");
        execute(&mut s, sql);
    }
    assert_eq!(rows(&mut s, "SELECT a FROM ch"), [[Datum::Int4(1)]]);
}
