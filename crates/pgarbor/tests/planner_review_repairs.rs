//! Repairs of costed planning: each answer is what PostgreSQL 18.6 gives for the same statements.
mod support;
use pgarbor::{Database, Session};
use support::{execute, seen, session};

fn plan(s: &mut Session, sql: &str) -> String {
    seen(s, sql).split("; ").collect::<Vec<_>>().join("\n")
}

#[test]
fn a_sub_select_in_the_target_list_is_costed() {
    let db = Database::in_memory().unwrap();
    let s = &mut session(&db, "main");
    execute(s, "CREATE TABLE a1 (id int primary key, k int, v int); CREATE TABLE b1 (id int, k int, v int)");
    execute(s, "INSERT INTO a1 SELECT g,g%7,g FROM generate_series(1,50) g; INSERT INTO b1 SELECT g,g%7,g FROM generate_series(1,50) g");
    execute(s, "ANALYZE a1; ANALYZE b1");
    let query = "SELECT a.id, (SELECT max(b.v) FROM b1 b WHERE b.k = a.k) FROM a1 a";
    let got = plan(s, &format!("EXPLAIN {query}"));
    assert!(got.starts_with("Seq Scan on a1 a  (cost=0.00..84.12 rows=50 width=8)"), "{got}");
    let got = plan(s, &format!("EXPLAIN {query} ORDER BY id LIMIT 3"));
    assert!(got.starts_with("Limit  (cost=0.14..5.86 rows=3 width=8)"), "{got}");
}
