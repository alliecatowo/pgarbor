//! Regression tests for wave-2 ruleutils/EXPLAIN deparsing fixes matching PostgreSQL 18.7.

use crate::support;

use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn explain_text(s: &mut pgarbor::Session, sql: &str) -> String {
    rows(s, sql)
        .into_iter()
        .filter_map(|r| match r.into_iter().next() {
            Some(Datum::Text(line)) => Some(line),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn explain_truncates_long_duplicate_alias_to_namedatalen() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE int8_tbl (q1 int8, q2 int8)");
    let long_alias = "x".repeat(63);
    let expected = format!("{}_1", "x".repeat(61));
    let sql = format!(
        "EXPLAIN (costs off) SELECT * FROM int8_tbl {long_alias} UNION ALL SELECT * FROM int8_tbl {long_alias}"
    );
    let plan = explain_text(&mut s, &sql);
    assert!(plan.contains(&expected), "expected {expected} in:\n{plan}");
    assert!(!plan.contains(&format!("{long_alias}_1")), "overlong alias in:\n{plan}");
}

#[test]
fn explain_values_whole_row_and_suffix_qualification() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    let plan = explain_text(
        &mut s,
        "EXPLAIN (verbose, costs off) \
         WITH cte AS MATERIALIZED (SELECT r FROM (VALUES (1,2),(3,4)) r) \
         SELECT (cte.r).column2, (ss.rr).column2 \
         FROM cte JOIN (SELECT rr.*::record AS rr FROM (VALUES (1,7),(3,8)) rr LIMIT 2) ss \
           ON (cte.r).column1 = (ss.rr).column1",
    );
    assert!(
        plan.contains("Output: ROW(\"*VALUES*_1\".column1, \"*VALUES*_1\".column2)"),
        "expected expanded ROW() for *VALUES*_1:\n{plan}"
    );
    let limit_plan = explain_text(
        &mut s,
        "EXPLAIN (verbose, costs off) \
         SELECT (r).column2 FROM (SELECT r FROM (VALUES (1,2),(3,4)) r LIMIT 1) ss",
    );
    assert!(
        limit_plan.contains("->  Limit\n        Output: (ROW(\"*VALUES*\".column1, \"*VALUES*\".column2))"),
        "expected parenthesized ROW() above Values Scan:\n{limit_plan}"
    );
}

#[test]
fn explain_qualifies_outputs_when_other_level_has_no_from() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    let cte_plan = explain_text(
        &mut s,
        "EXPLAIN (verbose, costs off) \
         WITH r(a,b) AS MATERIALIZED (VALUES (1, row(1,2))) \
         SELECT r, r IS NULL, r IS NOT NULL FROM r",
    );
    assert!(
        cte_plan.contains("Output: \"*VALUES*\".column1, \"*VALUES*\".column2"),
        "expected qualified VALUES output in:\n{cte_plan}"
    );
    let srf_plan = explain_text(
        &mut s,
        "EXPLAIN (verbose, costs off) \
         SELECT (ss.a).x, (ss.a).n FROM (SELECT information_schema._pg_expandarray(ARRAY[1,2]) AS a) ss",
    );
    assert!(
        srf_plan.contains("Output: (ss.a).x, (ss.a).n"),
        "expected qualified ss.a output in:\n{srf_plan}"
    );
}

#[test]
fn explain_collate_redundant_cast_and_sort_key() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE COLLATION ci_test (provider = icu, locale = '@colStrength=secondary', deterministic = false)",
    );
    execute(&mut s, "CREATE TABLE pagg_c (c text COLLATE ci_test)");
    let plan = explain_text(
        &mut s,
        "EXPLAIN (costs off) SELECT upper(c COLLATE ci_test), count(c) FROM pagg_c GROUP BY c COLLATE ci_test ORDER BY 1",
    );
    assert!(plan.contains("Sort Key: (upper(c)) COLLATE ci_test"), "unexpected plan:\n{plan}");
    assert!(plan.contains("Group Key: c\n"), "unexpected plan:\n{plan}");
    let plan_c = explain_text(
        &mut s,
        "EXPLAIN (costs off) SELECT c COLLATE \"C\", count(c) FROM pagg_c GROUP BY c COLLATE \"C\" ORDER BY 1",
    );
    assert!(plan_c.contains("Sort Key: ((c)::text) COLLATE \"C\""), "unexpected plan:\n{plan_c}");
    assert!(plan_c.contains("Group Key: (c)::text"), "unexpected plan:\n{plan_c}");
}
