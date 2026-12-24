//! A join condition that reads only outer levels does not count against the rows of its join, so it does not change
//! the join order (PostgreSQL 18.6, `join.sql`).

use pgarbor_types::Datum;

#[test]
fn a_pseudoconstant_join_condition_does_not_reorder_the_joins() {
    let db = pgarbor::Database::in_memory().unwrap();
    let mut s = crate::support::session(&db, "main");
    for sql in [
        "CREATE TABLE int8_tbl (q1 int8, q2 int8)",
        "INSERT INTO int8_tbl VALUES (123, 456), (123, 4567890123456789), (4567890123456789, 123), \
         (4567890123456789, 4567890123456789), (4567890123456789, -4567890123456789)",
        "CREATE TABLE int4_tbl (f1 int4)",
        "INSERT INTO int4_tbl VALUES (0), (123456), (-123456), (2147483647), (-2147483647)",
        "ANALYZE int8_tbl",
        "ANALYZE int4_tbl",
    ] {
        crate::support::execute(&mut s, sql);
    }
    let query = "SELECT exists(SELECT * FROM int8_tbl t1 LEFT JOIN (int8_tbl t2 INNER JOIN int8_tbl t3 ON x0.f1 = 1 \
                 LEFT JOIN int8_tbl t4 ON t2.q2 = t4.q2) ON t1.q1 = t2.q1) FROM int4_tbl x0";
    let plan = crate::support::rows(&mut s, &format!("EXPLAIN (COSTS OFF) {query}"));
    let lines: Vec<&str> = plan.iter().filter_map(|r| match &r[0] { Datum::Text(t) => Some(t.trim()), _ => None }).collect();
    let at = |line: &str| lines.iter().position(|l| *l == line);
    let (upper, lower) = (at("Join Filter: (t2.q2 = t4.q2)"), at("Join Filter: (t1.q1 = t2.q1)"));
    assert!(upper.is_some() && upper < lower, "{lines:?}");
    assert_eq!(crate::support::rows(&mut s, query), vec![vec![Datum::Bool(true)]; 5]);
}
