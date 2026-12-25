//! Targeted tests for PG 18.7 isolation lane 5D:
//! - `eval-plan-qual-dropped-column`
//! - `rowtypes-alter`
//! - `eval-plan-qual` (`selectresultforupdate`)
//! - `merge-join`
use crate::support;

use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, seen, session};

fn explain_text(s: &mut pgarbor::Session, sql: &str) -> String {
    rows(s, sql)
        .into_iter()
        .map(|r| match &r[0] {
            Datum::Text(t) => t.clone(),
            other => format!("{other:?}"),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn eval_plan_qual_dropped_column_inlines_srf() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE epq_row AS (gone int, wide bigint, varlen text, id int, v int)");
    execute(&mut s, "ALTER TYPE epq_row DROP ATTRIBUTE gone");
    execute(&mut s, "ALTER TYPE epq_row DROP ATTRIBUTE wide");
    execute(&mut s, "ALTER TYPE epq_row DROP ATTRIBUTE varlen");
    execute(&mut s, "CREATE TYPE epq_enum AS ENUM ('x')");
    execute(&mut s, "CREATE FUNCTION epq_cast(epq_enum) RETURNS int LANGUAGE plpgsql VOLATILE AS $$BEGIN RETURN 42; END$$");
    execute(&mut s, "CREATE CAST (epq_enum AS int) WITH FUNCTION epq_cast(epq_enum) AS ASSIGNMENT");
    execute(&mut s, "CREATE FUNCTION epq_function() RETURNS SETOF epq_row LANGUAGE sql STABLE AS $$SELECT 1 AS id, 'x'::epq_enum AS v ORDER BY 2$$");
    execute(&mut s, "CREATE TABLE epq_lock (id int PRIMARY KEY, n int)");
    execute(&mut s, "INSERT INTO epq_lock VALUES (1, 0)");

    let plan = explain_text(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT t.id, s.v FROM epq_lock t JOIN epq_function() s ON s.id = t.id FOR UPDATE OF t",
    );
    assert_eq!(
        plan,
        [
            "LockRows",
            "  ->  Nested Loop",
            "        ->  Subquery Scan on s",
            "              ->  Subquery Scan on \"*SELECT*\"",
            "                    ->  Result",
            "        ->  Index Scan using epq_lock_pkey on epq_lock t",
            "              Index Cond: (id = s.id)",
        ]
        .join("\n"),
        "unexpected plan:\n{plan}"
    );
    assert_eq!(
        seen(&mut s, "SELECT t.id, s.v FROM epq_lock t JOIN epq_function() s ON s.id = t.id FOR UPDATE OF t"),
        "1|42"
    );
}

#[test]
fn rowtypes_alter_parallel_seq_scan_output() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE rta_type AS (a int, b bytea)");
    execute(&mut s, "CREATE TABLE rta_ptab (id int, b bytea)");
    execute(&mut s, "INSERT INTO rta_ptab SELECT g, '\\x4649584d45' FROM generate_series(1, 10) g");
    execute(
        &mut s,
        "CREATE FUNCTION rta_wait_read(r rta_type) RETURNS text LANGUAGE plpgsql PARALLEL RESTRICTED AS $$ BEGIN RETURN r::text; END; $$",
    );
    execute(&mut s, "SET parallel_setup_cost = 0");
    execute(&mut s, "SET parallel_tuple_cost = 0");
    execute(&mut s, "SET min_parallel_table_scan_size = 0");
    execute(&mut s, "SET max_parallel_workers_per_gather = 2");
    execute(&mut s, "SET max_parallel_workers = 1");
    execute(&mut s, "SET parallel_leader_participation = off");

    let plan = explain_text(
        &mut s,
        "EXPLAIN (COSTS OFF, VERBOSE) SELECT rta_wait_read(r) FROM (SELECT ROW(id, b)::rta_type AS r FROM rta_ptab WHERE id = 1 OFFSET 0) s",
    );
    assert_eq!(
        plan,
        [
            "Subquery Scan on s",
            "  Output: rta_wait_read(s.r)",
            "  ->  Gather",
            "        Output: (ROW(rta_ptab.id, rta_ptab.b)::rta_type)",
            "        Workers Planned: 2",
            "        ->  Parallel Seq Scan on public.rta_ptab",
            "              Output: ROW(rta_ptab.id, rta_ptab.b)::rta_type",
            "              Filter: (rta_ptab.id = 1)",
        ]
        .join("\n"),
        "unexpected plan:\n{plan}"
    );
}

#[test]
fn eval_plan_qual_selectresultforupdate_plan() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE table_a (id integer, value text)");
    execute(&mut s, "INSERT INTO table_a VALUES (1, 'tableAValue')");
    execute(&mut s, "CREATE TABLE jointest AS SELECT generate_series(1,10) AS id, 0 AS data");
    execute(&mut s, "CREATE INDEX ON jointest(id)");

    let plan = explain_text(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF) SELECT * FROM (SELECT 1 AS x) ss1 JOIN (SELECT 7 AS y) ss2 ON true LEFT JOIN table_a a ON a.id = x, jointest jt WHERE jt.id = y FOR UPDATE OF jt, ss1, ss2",
    );
    assert_eq!(
        plan,
        [
            "LockRows",
            "  Output: 1, 7, a.id, a.value, jt.id, jt.data, jt.ctid, a.ctid",
            "  ->  Nested Loop Left Join",
            "        Output: 1, 7, a.id, a.value, jt.id, jt.data, jt.ctid, a.ctid",
            "        ->  Nested Loop",
            "              Output: jt.id, jt.data, jt.ctid",
            "              ->  Seq Scan on public.jointest jt",
            "                    Output: jt.id, jt.data, jt.ctid",
            "                    Filter: (jt.id = 7)",
            "              ->  Result",
            "        ->  Seq Scan on public.table_a a",
            "              Output: a.id, a.value, a.ctid",
            "              Filter: (a.id = 1)",
        ]
        .join("\n"),
        "unexpected plan:\n{plan}"
    );
}

#[test]
fn merge_join_plans() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE src (id int PRIMARY KEY, val int)");
    execute(&mut s, "CREATE TABLE tgt (id int PRIMARY KEY, val int)");
    execute(&mut s, "INSERT INTO src SELECT x, x*10 FROM generate_series(1,3) g(x)");
    execute(&mut s, "INSERT INTO tgt SELECT x, x FROM generate_series(1,3) g(x)");

    execute(&mut s, "BEGIN");
    execute(&mut s, "SET LOCAL enable_mergejoin = off; SET LOCAL enable_nestloop = off;");
    let hj = explain_text(
        &mut s,
        "EXPLAIN (verbose, costs off) MERGE INTO tgt USING src ON tgt.id = src.id WHEN MATCHED THEN UPDATE SET val = src.val WHEN NOT MATCHED THEN INSERT VALUES (src.id, src.val)",
    );
    execute(&mut s, "ROLLBACK");

    execute(&mut s, "BEGIN");
    execute(&mut s, "SET LOCAL enable_hashjoin = off; SET LOCAL enable_nestloop = off;");
    let mj = explain_text(
        &mut s,
        "EXPLAIN (verbose, costs off) MERGE INTO tgt USING src ON tgt.id = src.id WHEN MATCHED THEN UPDATE SET val = src.val WHEN NOT MATCHED THEN INSERT VALUES (src.id, src.val)",
    );
    execute(&mut s, "ROLLBACK");

    execute(&mut s, "BEGIN");
    execute(&mut s, "SET LOCAL enable_hashjoin = off; SET LOCAL enable_mergejoin = off;");
    let nl = explain_text(
        &mut s,
        "EXPLAIN (verbose, costs off) MERGE INTO tgt USING src ON tgt.id = src.id WHEN MATCHED THEN UPDATE SET val = src.val WHEN NOT MATCHED THEN INSERT VALUES (src.id, src.val)",
    );
    execute(&mut s, "ROLLBACK");

    assert_eq!(
        hj,
        [
            "Merge on public.tgt",
            "  ->  Hash Left Join",
            "        Output: tgt.ctid, src.val, src.id, src.ctid",
            "        Inner Unique: true",
            "        Hash Cond: (src.id = tgt.id)",
            "        ->  Seq Scan on public.src",
            "              Output: src.val, src.id, src.ctid",
            "        ->  Hash",
            "              Output: tgt.ctid, tgt.id",
            "              ->  Seq Scan on public.tgt",
            "                    Output: tgt.ctid, tgt.id",
        ]
        .join("\n"),
        "hj:\n{hj}\n\nmj:\n{mj}\n\nnl:\n{nl}"
    );
    assert_eq!(
        mj,
        [
            "Merge on public.tgt",
            "  ->  Merge Left Join",
            "        Output: tgt.ctid, src.val, src.id, src.ctid",
            "        Inner Unique: true",
            "        Merge Cond: (src.id = tgt.id)",
            "        ->  Index Scan using src_pkey on public.src",
            "              Output: src.val, src.id, src.ctid",
            "        ->  Index Scan using tgt_pkey on public.tgt",
            "              Output: tgt.ctid, tgt.id",
        ]
        .join("\n"),
        "mj:\n{mj}"
    );
    assert_eq!(
        nl,
        [
            "Merge on public.tgt",
            "  ->  Nested Loop Left Join",
            "        Output: tgt.ctid, src.val, src.id, src.ctid",
            "        Inner Unique: true",
            "        ->  Seq Scan on public.src",
            "              Output: src.val, src.id, src.ctid",
            "        ->  Index Scan using tgt_pkey on public.tgt",
            "              Output: tgt.ctid, tgt.id",
            "              Index Cond: (tgt.id = src.id)",
        ]
        .join("\n"),
        "nl:\n{nl}"
    );
}
