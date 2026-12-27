//! Wave 9H integration tests covering self-join elimination for expression unique
//! indexes, matching constant/stable-pseudoconstant keys, and equal-strength row
//! marks; user-defined SQL operator inlining; outer-join `ON NULL` preservation;
//! and regex default selectivity when expression-index stats are inaccessible.

use crate::support;

use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn explain_lines(s: &mut pgarbor::Session, sql: &str) -> Vec<String> {
    rows(s, sql)
        .into_iter()
        .flatten()
        .map(|d| match d {
            Datum::Text(t) => t,
            other => format!("{other:?}"),
        })
        .collect()
}

#[test]
fn self_join_eliminates_expression_unique_index_and_pseudoconstants() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE sj (a int UNIQUE, b int, c int);
         CREATE UNIQUE INDEX sj_fn_idx ON sj((a * a));
         INSERT INTO sj VALUES (1, 1, 1), (2, 1, 2), (3, 1, 3);
         ANALYZE sj;",
    );
    let plan = explain_lines(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT * FROM sj j1, sj j2
         WHERE j1.b = j2.b AND j1.a*j1.a = 1 AND j2.a*j2.a = 1",
    );
    assert_eq!(plan.len(), 2, "expected single Seq Scan plan, got {plan:?}");
    assert!(plan[0].contains("Seq Scan on sj j2"), "got {plan:?}");
    assert!(plan[1].contains("Filter: ((b IS NOT NULL) AND ((a * a) = 1))"), "got {plan:?}");

    let diff_const = explain_lines(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT * FROM sj j1, sj j2
         WHERE j1.b = j2.b AND j1.a*j1.a = 1 AND j2.a*j2.a = 2",
    );
    assert!(diff_const.iter().any(|l| l.contains("Nested Loop")), "mismatching constants must not merge: {diff_const:?}");

    let stable_plan = explain_lines(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT * FROM sj j1, sj j2
         WHERE j1.b = j2.b
           AND (j1.a*j1.a) = (EXTRACT(DOW FROM current_timestamp(0))/15 + 3)::int
           AND (EXTRACT(DOW FROM current_timestamp(0))/15 + 3)::int = (j2.a*j2.a)",
    );
    assert_eq!(stable_plan.len(), 2, "expected stable pseudoconstant self-join elimination, got {stable_plan:?}");
    assert!(stable_plan[0].contains("Seq Scan on sj j2"), "got {stable_plan:?}");
    assert!(stable_plan[1].contains("b IS NOT NULL"), "got {stable_plan:?}");

    let volatile_plan = explain_lines(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT * FROM sj j1, sj j2
         WHERE j1.b = j2.b
           AND (j1.a*j1.c/3) = (random()/3 + 3)::int
           AND (random()/3 + 3)::int = (j2.a*j2.c/3)",
    );
    assert!(volatile_plan.iter().any(|l| l.contains("Nested Loop")), "volatile quals must not merge: {volatile_plan:?}");
}

#[test]
fn self_join_eliminates_equal_row_marks_only() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE sj_lock (a int UNIQUE, b int);
         INSERT INTO sj_lock VALUES (1, 10), (2, 20);
         ANALYZE sj_lock;",
    );
    let eq_mark = explain_lines(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT a1.a FROM sj_lock a1, sj_lock a2 WHERE (a1.a = a2.a) FOR UPDATE",
    );
    assert_eq!(eq_mark.len(), 3, "expected LockRows over single Seq Scan, got {eq_mark:?}");
    assert!(eq_mark[0].contains("LockRows"), "got {eq_mark:?}");
    assert!(eq_mark[1].contains("Seq Scan on sj_lock a2"), "got {eq_mark:?}");
    assert!(eq_mark[2].contains("Filter: (a IS NOT NULL)"), "got {eq_mark:?}");

    let diff_mark = explain_lines(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT a1.a FROM sj_lock a1, sj_lock a2 WHERE (a1.a = a2.a) FOR UPDATE OF a1 FOR SHARE OF a2",
    );
    assert!(diff_mark.iter().any(|l| l.contains("Join")), "mismatched row marks must not merge: {diff_mark:?}");

    let one_mark = explain_lines(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT a1.a FROM sj_lock a1, sj_lock a2 WHERE (a1.a = a2.a) FOR UPDATE OF a1",
    );
    assert!(one_mark.iter().any(|l| l.contains("Join")), "single-side row mark must not merge: {one_mark:?}");
}

#[test]
fn user_defined_sql_operator_is_inlined_in_where() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE op_t (a bigint, b text);
         INSERT INTO op_t VALUES (1, '1'), (2, '3');
         CREATE FUNCTION bogus_int8_text_eq(int8, text) RETURNS boolean
           LANGUAGE sql AS 'select $1::text = $2';
         CREATE OPERATOR = (procedure = bogus_int8_text_eq, leftarg = int8, rightarg = text);",
    );
    let plan = explain_lines(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT * FROM op_t WHERE a = b",
    );
    assert!(
        plan.iter().any(|l| l.contains("(a)::text = b") && !l.contains("OPERATOR(")),
        "expected user-defined SQL operator to be inlined, got {plan:?}",
    );
}

#[test]
fn outer_join_on_null_preserves_null_boolean_filter() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE oj_a (f1 int);
         CREATE TABLE oj_b (f1 int);
         INSERT INTO oj_a VALUES (1), (2);",
    );
    let plan = explain_lines(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT oj_a.f1 FROM oj_b RIGHT JOIN oj_a ON NULL",
    );
    assert!(
        plan.iter().any(|l| l.contains("Join Filter: NULL::boolean")),
        "expected Join Filter: NULL::boolean, got {plan:?}",
    );
}

#[test]
fn inherit_regex_default_selectivity_without_expr_index_stats() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE permtest_parent (a int, b text, c text) PARTITION BY LIST (a);
         CREATE TABLE permtest_child (b text, c text, a int) PARTITION BY LIST (b);
         CREATE TABLE permtest_grandchild (c text, b text, a int);
         ALTER TABLE permtest_child ATTACH PARTITION permtest_grandchild FOR VALUES IN ('a');
         ALTER TABLE permtest_parent ATTACH PARTITION permtest_child FOR VALUES IN (1);
         CREATE INDEX ON permtest_parent (left(c, 3));
         INSERT INTO permtest_parent
           SELECT 1, 'a', left(md5(i::text), 5) FROM generate_series(0, 100) i;
         ANALYZE permtest_parent;
         CREATE ROLE regress_no_child_access;
         REVOKE ALL ON permtest_grandchild FROM regress_no_child_access;
         GRANT SELECT (a, c) ON permtest_parent TO regress_no_child_access;",
    );
    execute(&mut s, "SET SESSION AUTHORIZATION regress_no_child_access;");
    let col_plan = explain_lines(
        &mut s,
        "EXPLAIN (COSTS OFF)
         SELECT p2.a, p1.c FROM permtest_parent p1 INNER JOIN permtest_parent p2
         ON p1.a = p2.a AND p1.c ~ 'a1$'",
    );
    assert!(
        col_plan.iter().any(|l| l.contains("Nested Loop")),
        "readable column regex should use stats (Nested Loop), got {col_plan:?}",
    );
    let expr_plan = explain_lines(
        &mut s,
        "EXPLAIN (COSTS OFF)
         SELECT p2.a, p1.c FROM permtest_parent p1 INNER JOIN permtest_parent p2
         ON p1.a = p2.a AND left(p1.c, 3) ~ 'a1$'",
    );
    assert!(
        expr_plan.iter().any(|l| l.contains("Hash Join")),
        "inaccessible expression-index stats should use regexeqsel (0.04 -> Hash Join), got {expr_plan:?}",
    );
}
