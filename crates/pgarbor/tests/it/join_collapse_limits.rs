//! `join_collapse_limit` and `from_collapse_limit` keep the joins as written. The plans are those of PostgreSQL 18.7.
use crate::support;
use pgarbor::Database;
use pgarbor_types::Datum;
use support::*;

#[test]
fn collapse_limits_keep_the_joins_as_written() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    s.simple_query(
        "CREATE TABLE c1(a int, b int); CREATE TABLE c2(a int, b int); CREATE TABLE c3(a int, b int);
         INSERT INTO c1 SELECT g, g FROM generate_series(1, 1000) g;
         INSERT INTO c2 SELECT g, g FROM generate_series(1, 100) g;
         INSERT INTO c3 SELECT g, g FROM generate_series(1, 10) g;
         ANALYZE",
    )
    .expect("setup");
    let plan = |s: &mut pgarbor::Session, query: &str| -> Vec<String> {
        rows(s, &format!("EXPLAIN (COSTS OFF) {query}"))
            .iter()
            .map(|r| match &r[0] {
                Datum::Text(line) => line.clone(),
                other => panic!("expected text: {other:?}"),
            })
            .collect()
    };
    s.simple_query("SET join_collapse_limit = 1").expect("set");
    let written = [
        "Hash Join",
        "  Hash Cond: (c2.b = c3.b)",
        "  ->  Hash Join",
        "        Hash Cond: (c1.a = c2.a)",
        "        ->  Seq Scan on c1",
        "        ->  Hash",
        "              ->  Seq Scan on c2",
        "  ->  Hash",
        "        ->  Seq Scan on c3",
    ];
    assert_eq!(plan(&mut s, "SELECT * FROM c1 JOIN c2 ON c1.a = c2.a JOIN c3 ON c2.b = c3.b"), written);
    s.simple_query("RESET join_collapse_limit; SET from_collapse_limit = 1").expect("set");
    let apart = [
        "Hash Join",
        "  Hash Cond: (c1.a = c2.a)",
        "  ->  Seq Scan on c1",
        "  ->  Hash",
        "        ->  Nested Loop",
        "              Join Filter: (c2.b < c3.b)",
        "              ->  Seq Scan on c2",
        "              ->  Materialize",
        "                    ->  Seq Scan on c3",
    ];
    assert_eq!(plan(&mut s, "SELECT * FROM c1, (SELECT c2.a, c3.b FROM c2, c3 WHERE c2.b < c3.b) s WHERE c1.a = s.a"), apart);
}
