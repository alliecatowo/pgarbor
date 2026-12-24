//! A semijoin with at most one row on its right side for each on the left is an inner join (PG 18.7
//! `reduce_unique_semijoins`).
use crate::support;
use pgarbor::Database;
use pgarbor_types::Datum;
use support::*;

#[test]
fn a_semijoin_over_a_unique_key_is_an_inner_join() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    s.simple_query(
        "CREATE TABLE it(a int PRIMARY KEY, b int); CREATE TABLE iu(a int PRIMARY KEY, b int);
         INSERT INTO it SELECT g, g % 7 FROM generate_series(1, 2000) g;
         INSERT INTO iu SELECT g, g % 5 FROM generate_series(1, 200) g; ANALYZE",
    )
    .expect("setup");
    let lines: Vec<String> = rows(&mut s, "EXPLAIN (COSTS OFF) SELECT * FROM it WHERE EXISTS (SELECT 1 FROM iu WHERE iu.a = it.b)")
        .iter()
        .map(|r| match &r[0] {
            Datum::Text(line) => line.clone(),
            other => panic!("expected text: {other:?}"),
        })
        .collect();
    assert_eq!(lines, ["Hash Join", "  Hash Cond: (it.b = iu.a)", "  ->  Seq Scan on it", "  ->  Hash", "        ->  Seq Scan on iu"]);
}
