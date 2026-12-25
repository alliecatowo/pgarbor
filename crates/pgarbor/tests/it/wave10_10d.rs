//! Integration tests for Wave 10 Lane 10d (`partition_prune` and `equivclass`):
//! - `partition_prune:2076`: push SubPlans whose args only reference outer rels into parameterized
//!   partitioned index scans (`optimizer/initsplan.rs::unmovable_plan`).
//! - `equivclass:210, 233, 264`: flatten user FROM-subqueries computing expressions over a simple
//!   `UNION ALL` inside an outer `UNION ALL`, while preserving binder-synthesized implicit coercion
//!   wrappers (`union.out:1505`).
//! - `equivclass:479`: collapse constraint-free domain casts (including builtin
//!   `information_schema.sql_identifier`) while preserving constrained domains.
//! - `partition_prune:4371`: verify parallel append UNION ALL execution stays exact.

use crate::support::{execute, rows, session};
use pgarbor::Database;
use pgarbor_types::Datum;

fn plan_text(s: &mut pgarbor::Session, sql: &str) -> String {
    rows(s, sql)
        .into_iter()
        .map(|r| match r.first() {
            Some(Datum::Text(t)) => t.clone(),
            other => format!("{other:?}"),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn partition_prune_pushes_outer_only_subplan_into_index_scan() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE int4_tbl (f1 int4)");
    execute(&mut s, "INSERT INTO int4_tbl VALUES (0), (1), (2)");
    execute(&mut s, "CREATE TABLE asptab (id int primary key) PARTITION BY RANGE (id)");
    execute(&mut s, "CREATE TABLE asptab0 PARTITION OF asptab FOR VALUES FROM (0) TO (1)");
    execute(&mut s, "CREATE TABLE asptab1 PARTITION OF asptab FOR VALUES FROM (1) TO (2)");
    execute(&mut s, "INSERT INTO asptab VALUES (0), (1)");

    let query = "SELECT * FROM \
        (SELECT EXISTS (SELECT 1 FROM int4_tbl tinner WHERE f1 = touter.f1) AS b \
         FROM int4_tbl touter) ss, asptab \
        WHERE asptab.id > ss.b::int";
    let plan = plan_text(&mut s, &format!("EXPLAIN (COSTS OFF) {query}"));
    assert!(plan.contains("Index Only Scan using asptab0_pkey"), "plan:\n{plan}");
    assert!(plan.contains("Index Only Scan using asptab1_pkey"), "plan:\n{plan}");
    assert!(!plan.contains("Join Filter:"), "plan:\n{plan}");
    assert_eq!(rows(&mut s, query).len(), 0);
}

#[test]
fn equivclass_flattens_nested_union_all_and_preserves_implicit_coercion() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE ec1 (ff int8 primary key, f1 int8)");
    execute(&mut s, "CREATE UNIQUE INDEX ec1_expr2 ON ec1 ((ff + 2 + 1))");
    execute(&mut s, "CREATE UNIQUE INDEX ec1_expr3 ON ec1 ((ff + 3 + 1))");
    execute(&mut s, "CREATE UNIQUE INDEX ec1_expr4 ON ec1 ((ff + 4))");
    execute(&mut s, "SET enable_hashjoin = off");
    execute(&mut s, "SET enable_mergejoin = off");

    let plan = plan_text(
        &mut s,
        "EXPLAIN (COSTS OFF) \
         SELECT * FROM ec1, \
           (SELECT ff + 1 AS x FROM \
              (SELECT ff + 2 AS ff FROM ec1 \
               UNION ALL \
               SELECT ff + 3 AS ff FROM ec1) ss0 \
            UNION ALL \
            SELECT ff + 4 AS x FROM ec1) AS ss1 \
         WHERE ss1.x = ec1.f1 AND ec1.ff = 42::int8",
    );
    assert!(!plan.contains("->  Result"), "expected flat Append without Result wrapper:\n{plan}");
    assert!(plan.contains("Index Scan using ec1_expr2"), "plan:\n{plan}");
    assert!(plan.contains("Index Scan using ec1_expr3"), "plan:\n{plan}");
    assert!(plan.contains("Index Scan using ec1_expr4"), "plan:\n{plan}");

    let coerced = plan_text(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF) \
         SELECT NULL::int[] UNION ALL SELECT NULL::int[] UNION ALL SELECT NULL::bigint[]",
    );
    assert!(coerced.contains("->  Result"), "implicit array coercion wrapper must remain:\n{coerced}");
    assert!(coerced.contains("->  Append"), "plan:\n{coerced}");
}

#[test]
fn equivclass_collapses_dummy_domain_casts_and_keeps_constrained_domains() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TEMP TABLE undername (f1 name, f2 int)");
    execute(&mut s, "INSERT INTO undername VALUES ('foo', 1), ('bar', 2)");
    execute(
        &mut s,
        "CREATE TEMP VIEW overview AS SELECT f1::information_schema.sql_identifier AS sqli, f2 FROM undername",
    );
    let plan = plan_text(&mut s, "EXPLAIN (COSTS OFF) SELECT * FROM overview WHERE sqli = 'foo' ORDER BY sqli");
    assert_eq!(plan, "Seq Scan on undername\n  Filter: (f1 = 'foo'::name)");
    assert_eq!(rows(&mut s, "SELECT f2 FROM overview WHERE sqli = 'foo' ORDER BY sqli"), vec![vec![Datum::Int4(1)]]);

    execute(&mut s, "CREATE DOMAIN non_empty_name AS name CHECK (length(VALUE::text) > 0)");
    let constrained = plan_text(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT * FROM undername WHERE (f1::non_empty_name)::name = 'foo'",
    );
    assert!(constrained.contains("::non_empty_name"), "constrained domain must stay:\n{constrained}");
}

#[test]
fn partition_prune_parallel_append_union_all_executes_exact() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    execute(&mut s, "SET parallel_setup_cost = 0");
    execute(&mut s, "SET parallel_tuple_cost = 0");
    execute(&mut s, "SET min_parallel_table_scan_size = 0");
    execute(&mut s, "CREATE TABLE listp (a int) PARTITION BY LIST (a)");
    execute(&mut s, "CREATE TABLE listp_12 PARTITION OF listp FOR VALUES IN (1, 2) PARTITION BY LIST (a)");
    execute(&mut s, "CREATE TABLE listp_12_1 PARTITION OF listp_12 FOR VALUES IN (1)");
    execute(&mut s, "CREATE TABLE listp_12_2 PARTITION OF listp_12 FOR VALUES IN (2)");
    execute(&mut s, "INSERT INTO listp VALUES (1), (2)");
    execute(&mut s, "ALTER TABLE listp_12_1 SET (parallel_workers = 0)");

    let out = rows(
        &mut s,
        "SELECT a FROM listp WHERE a = (SELECT 1) UNION ALL SELECT a FROM listp WHERE a = (SELECT 2) ORDER BY a",
    );
    assert_eq!(out, vec![vec![Datum::Int4(1)], vec![Datum::Int4(2)]]);
}
