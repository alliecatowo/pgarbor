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

#[test]
fn delete_and_update_compute_the_values_of_the_sub_queries_that_their_conditions_merge() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE a (id int PRIMARY KEY); CREATE TABLE b (id int PRIMARY KEY); CREATE TABLE c (id int, z int);
         CREATE TABLE vg (id int, p int, g int GENERATED ALWAYS AS (coalesce(p, 0)) VIRTUAL);
         INSERT INTO a VALUES (1), (2); INSERT INTO b VALUES (1); INSERT INTO c VALUES (1, 1), (2, 2), (7, NULL), (8, 7);
         INSERT INTO vg VALUES (1, 1);",
    );
    let q = "SELECT q.k FROM a LEFT JOIN (SELECT id, 1 AS k FROM b) q USING (id)";
    let exists = "EXISTS (SELECT 1 FROM a LEFT JOIN (SELECT id, 1 AS k FROM b) q USING (id) WHERE q.k = c.z)";
    let cases = [
        (format!("DELETE FROM c WHERE z IN ({q}) RETURNING id::text"), "1"),
        (format!("UPDATE c SET z = z WHERE z IN ({q}) RETURNING id::text"), "1"),
        (format!("DELETE FROM c WHERE {exists} RETURNING id::text"), "1"),
        (format!("DELETE FROM c WHERE NOT {exists} RETURNING id::text"), "2 7 8"),
        (
            "DELETE FROM c WHERE z IN (SELECT coalesce(q.k, 2) FROM a LEFT JOIN (SELECT id, 1 AS k FROM b) q USING (id)) RETURNING id::text".into(),
            "1 2",
        ),
        ("DELETE FROM c WHERE z IN (SELECT q.g FROM a LEFT JOIN vg q USING (id)) RETURNING id::text".into(), "1"),
        (format!("WITH d AS (DELETE FROM c WHERE z IN ({q}) RETURNING id) SELECT id::text FROM d"), "1"),
    ];
    for (sql, expected) in &cases {
        execute(&mut s, "BEGIN");
        assert_eq!(rows(&mut s, sql), *expected, "{sql}");
        execute(&mut s, "ROLLBACK");
    }
}

#[test]
fn a_value_follows_the_rows_that_are_left_after_several_rows_without_from_are_dropped() {
    check(&[(
        "SELECT coalesce(q1.c, '-') FROM ((SELECT a, b, c FROM t1 WHERE a IS NOT NULL OR b > 1) q1 FULL JOIN ((SELECT 3 AS k0, 7 AS k2) AS q4 \
         JOIN (p q5 CROSS JOIN LATERAL (SELECT q5.a AS k1 FROM t2 q6 WHERE EXISTS (SELECT * FROM t1 q7 WHERE q7.a = q6.a)) AS q9) \
         ON q4.k2 = q5.b) ON q1.a = q4.k0) ORDER BY 1",
        "- x x x y",
    )]);
}

#[test]
fn a_whole_row_of_a_values_list_leaves_a_condition_free_to_move_above_an_outer_join() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, TABLES);
    execute(
        &mut s,
        "CREATE TABLE h (a int, b int, c text); CREATE TABLE h1 () INHERITS (h);
         INSERT INTO h VALUES (1, 3, 'y'), (NULL, NULL, 'x'); INSERT INTO h1 VALUES (2, 2, NULL), (3, NULL, 'z');",
    );
    let sql = "SELECT coalesce(q1.b::text, '-') FROM t2 q1 LEFT JOIN LATERAL (SELECT q1.a AS k0 FROM h q2 JOIN (VALUES (1), (2)) q3 \
               ON q2.a = q3.column1 AND (CASE WHEN q3 IS NOT NULL THEN 6 END) <> q1.a) q6 ON true ORDER BY 1";
    assert_eq!(rows(&mut s, sql), "- - 1 1 2 2 3 3");
}

#[test]
fn a_lateral_row_source_with_a_presence_marker_keeps_the_conditions_that_read_outer_rows() {
    check(&[
        (
            "SELECT x.a::text || coalesce(q5::text, '-') FROM p x LEFT JOIN (t1 q2 JOIN LATERAL (SELECT q2.a + 0 AS k1 UNION ALL SELECT NULL::int) q5 \
             ON q2.a = q5.k1) ON x.a = q2.a WHERE x.a < 3 ORDER BY 1",
            "1(1) 1(1) 1(1) 1(1) 2(2)",
        ),
        (
            "SELECT count(*)::text FROM (e q1 FULL JOIN (SELECT (SELECT max(q7.a) FROM t2 q7 WHERE q7.a IS NOT DISTINCT FROM \
             (CASE WHEN q5 IS NOT NULL THEN 6 END)) AS k0 FROM (t1 q2 JOIN LATERAL (SELECT (CASE WHEN row(q2.a, (CASE WHEN row(1, 0) IS NULL \
             THEN 1 ELSE 0 END)) IS NULL THEN 1 ELSE 0 END) AS k0, abs((CASE WHEN q2 IS NOT NULL THEN 6 END)) AS k1 FROM p q3 UNION ALL \
             SELECT NULL::int, NULL::int) q5 ON q2.a = q5.k1)) q8 ON q1.a = q8.k0)",
            "0",
        ),
    ]);
}

#[test]
fn nested_lateral_sub_queries_under_not_exists_plan_without_recursing() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, TABLES);
    execute(&mut s, "CREATE VIEW sb WITH (security_barrier) AS SELECT a, b, c FROM t1 WHERE a IS NOT NULL OR b > 1");
    let sql = "SELECT coalesce(q6.k0::text, '-') FROM (t2 q1 LEFT JOIN (p q2 LEFT JOIN LATERAL (SELECT (CASE WHEN q3 IS NOT NULL THEN 6 END) AS k0, \
               (SELECT (CASE WHEN 2 IS NULL THEN 9 END)) AS k1, q3.b AS k2 FROM sb q3 WHERE (q2.c = 'x' AND q3.b IN (SELECT q4.a + 0 FROM t3 q4 \
               GROUP BY 1))) AS q6 ON NOT NOT (q2.b IS NOT NULL)) ON q2.c = q2.c) WHERE NOT EXISTS (SELECT 1 FROM sb q7 WHERE NOT (q6.k1 < NULL::int)) \
               ORDER BY 1";
    assert_eq!(rows(&mut s, sql), "- - - - - - - - - - - - 6 6 6 6");
}
