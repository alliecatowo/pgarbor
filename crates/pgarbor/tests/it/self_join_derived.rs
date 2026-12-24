//! A table joined twice to another on its key is joined to itself (PG 18.7 `remove_useless_self_joins`), also where the
//! outer joins become inner only by the condition of a join above them.
use crate::support;
use pgarbor::{Database, StatementResult};
use pgarbor_types::Datum;
use support::*;

#[test]
fn a_self_join_that_follows_from_two_conditions_is_removed() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    s.simple_query(
        "CREATE TABLE t(id int PRIMARY KEY, x int); CREATE TABLE u(id int PRIMARY KEY);
         INSERT INTO t SELECT g, g FROM generate_series(1, 5) g; INSERT INTO u VALUES (1), (2); ANALYZE",
    )
    .expect("setup");
    let query = "SELECT count(*) FROM (SELECT s1.id FROM u LEFT JOIN
        (SELECT s0.id FROM u LEFT JOIN t s0 USING (id)) s1 USING (id)) z";
    let lines: Vec<String> = rows(&mut s, &format!("EXPLAIN (COSTS OFF) {query}"))
        .iter()
        .map(|r| match &r[0] {
            Datum::Text(line) => line.clone(),
            other => panic!("expected text: {other:?}"),
        })
        .collect();
    assert_eq!(lines.iter().filter(|l| l.contains("Seq Scan on u")).count(), 2, "{lines:?}");
    assert_eq!(rows(&mut s, query), [[Datum::Int8(2)]]);
}

#[test]
fn two_tables_equal_to_the_same_third_column_are_one_row() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    s.simple_query("CREATE TABLE t(id int PRIMARY KEY, x int); CREATE TABLE u(id int PRIMARY KEY)").expect("setup");
    let plan = rows(&mut s, "EXPLAIN (COSTS OFF) SELECT count(*) FROM u JOIN t s1 ON s1.id = u.id JOIN t s2 ON s2.id = u.id");
    let scans = plan.iter().filter(|r| matches!(&r[0], Datum::Text(line) if line.contains(" on t "))).count();
    assert_eq!(scans, 1, "{plan:?}");
}

#[test]
fn a_condition_on_the_kept_copy_stays_above_an_anti_join() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (id int PRIMARY KEY, f float8, b int)");
    execute(&mut s, "CREATE TABLE u (x int)");
    execute(&mut s, "INSERT INTO t VALUES (1, 1, NULL), (2, 3, NULL), (3, 2, NULL)");
    let sql = "SELECT concat(r0.id, ':', r1.id) FROM (SELECT * FROM t q WHERE NOT EXISTS (SELECT 1 FROM u WHERE u.x = q.b)) r0 \
               JOIN t r1 ON r0.f = r1.id WHERE r0.id = r1.id";
    let out = s.simple_query(sql).expect("query");
    let StatementResult::Rows { rows, .. } = &out[0].result else { panic!("rows") };
    let got: Vec<_> = rows.iter().map(|r| r[0].as_str().unwrap_or("")).collect();
    assert_eq!(got, ["1:1"]);
}
