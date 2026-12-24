//! Queries whose sub-queries become part of the joins around them still have an order to join them in, and every value
//! is where the plan reads it. Expected values come from PostgreSQL 18.7.
use crate::support::{execute, session};
use pgarbor::{Database, Session, StatementResult};

/// The rows of the last statement, one column each.
fn rows(s: &mut Session, sql: &str) -> String {
    let out = s.simple_query(sql).unwrap_or_else(|e| panic!("{sql}: {} {}", e.sqlstate.code(), e.message));
    match &out.last().expect("a statement").result {
        StatementResult::Rows { rows, .. } => rows.iter().map(|r| r[0].as_str().unwrap_or("NULL").to_string()).collect::<Vec<_>>().join(" "),
        other => panic!("expected rows: {other:?}"),
    }
}

fn check(cases: &[(&str, &str)]) {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, TABLES);
    for (sql, expected) in cases {
        assert_eq!(rows(&mut s, sql), *expected, "{sql}");
    }
}

const TABLES: &str = "
    CREATE TABLE t1 (a int, b int, c text);
    INSERT INTO t1 VALUES (1, 1, 'x'), (1, 1, 'x'), (2, NULL, 'y'), (NULL, 3, NULL), (3, 2, 'x'), (NULL, NULL, NULL);
    CREATE TABLE t2 (a int PRIMARY KEY, b int, c text);
    INSERT INTO t2 VALUES (1, 2, 'x'), (2, NULL, NULL), (3, 3, 'z'), (5, 1, 'y');
    CREATE TABLE t3 (a int, b int, c text);
    INSERT INTO t3 VALUES (NULL, 1, 'x'), (2, 2, NULL), (2, 2, NULL), (4, NULL, 'w');
    CREATE TABLE p (a int, b int, c text) PARTITION BY RANGE (a);
    CREATE TABLE p0 PARTITION OF p FOR VALUES FROM (0) TO (2);
    CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (2) TO (4);
    CREATE TABLE pd PARTITION OF p DEFAULT;
    INSERT INTO p VALUES (1, 1, 'x'), (2, NULL, 'y'), (3, 3, NULL), (NULL, 2, 'z'), (5, NULL, NULL), (1, NULL, 'x');
    CREATE TABLE e (a int, b int, c text);";

#[test]
fn a_semijoin_below_another_join_leaves_an_order_for_that_join() {
    check(&[
        ("SELECT count(*)::text FROM t1 x LEFT JOIN t2 y ON y.a IN (SELECT z.a FROM t3 z) FULL JOIN t3 w ON x.b = w.a", "9"),
        ("SELECT count(*)::text FROM t1 x LEFT JOIN t2 y ON EXISTS (SELECT 1 FROM t3 z WHERE z.a = y.a) FULL JOIN t3 w ON x.b = w.a", "9"),
        (
            "SELECT q2.a::text || ':' || coalesce(q6.k0::text, '-') FROM p q2 LEFT JOIN LATERAL (SELECT q3.b AS k0 FROM t1 q3 \
             WHERE q2.c = 'x' AND q3.b IN (SELECT q4.a FROM t3 q4)) q6 ON true WHERE NOT EXISTS (SELECT 1 FROM t1 q7 WHERE q6.k0 < 0) ORDER BY 1",
            "1:2 1:2 2:- 3:- 5:- NULL",
        ),
    ]);
}

#[test]
fn a_full_join_tells_the_side_of_a_value_that_simplifies_to_a_constant() {
    check(&[("SELECT count(*)::text FROM (SELECT coalesce(1, q2.a) AS k3 FROM t1 q2) q4 FULL JOIN e q7 ON q4.k3 = q7.a", "6")]);
}
