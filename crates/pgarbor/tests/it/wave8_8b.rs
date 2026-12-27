//! Targeted regression tests for Wave 8B (`collate.icu.utf8`, `rangefuncs`,
//! `returning`, `merge`, `updatable_views`, `groupingsets`, `misc_functions`).
use crate::support::{execute, rows, session};
use pgarbor::Database;
use pgarbor_types::Datum;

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
fn collate_icu_memoize_and_pagg_tab3_omit_spurious_text_casts() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE COLLATION case_insensitive (provider = icu, locale = 'und-u-ks-level2', deterministic = false)",
        "CREATE COLLATION case_sensitive (provider = icu, locale = 'und-u-ks-level3', deterministic = true)",
        "CREATE TABLE test3cs (x text COLLATE case_sensitive)",
        "CREATE TABLE test1ci (x text COLLATE case_insensitive)",
        "INSERT INTO test3cs VALUES ('abc'), ('ABC'), ('def'), ('ghi')",
        "INSERT INTO test1ci VALUES ('abc'), ('def'), ('ghi')",
        "CREATE INDEX test1ci_x_idx ON test1ci (x)",
        "CREATE INDEX test3cs_x_idx ON test3cs (x)",
        "CREATE TABLE test_memoize_ci (x text COLLATE case_insensitive)",
        "INSERT INTO test_memoize_ci SELECT x FROM test3cs, generate_series(1, 10)",
        "ANALYZE test_memoize_ci",
        "CREATE TABLE pagg_tab3 (a text, c text COLLATE case_insensitive) PARTITION BY LIST (c COLLATE \"C\")",
        "CREATE TABLE pagg_tab3_p1 PARTITION OF pagg_tab3 FOR VALUES IN ('a', 'b')",
        "CREATE TABLE pagg_tab3_p2 PARTITION OF pagg_tab3 FOR VALUES IN ('B', 'A')",
        "INSERT INTO pagg_tab3 (a, c) SELECT substr('abAB', (i % 4) + 1, 1), substr('abAB', (i % 2) + 1, 1) FROM generate_series(0, 19) i",
        "ANALYZE pagg_tab3",
    ] {
        execute(&mut s, sql);
    }

    // Line 2184: Memoize Index Only Scan keeps plain `t1.x` (no `::text`).
    execute(&mut s, "BEGIN");
    execute(&mut s, "SET LOCAL enable_hashjoin TO off");
    execute(&mut s, "SET LOCAL enable_mergejoin TO off");
    let memo = explain_text(
        &mut s,
        "EXPLAIN (COSTS OFF)
         SELECT t2.x, count(*) FROM test_memoize_ci t1
           LEFT JOIN test3cs t2 ON t2.x COLLATE case_sensitive = t1.x
         GROUP BY t2.x ORDER BY t2.x",
    );
    assert!(memo.contains("Index Cond: (x = t1.x)"), "expected plain t1.x:\n{memo}");
    assert!(!memo.contains("(t1.x)::text"), "unexpected (t1.x)::text:\n{memo}");
    execute(&mut s, "ROLLBACK");

    // Lines 2124/2127/2150: Unique/HashAggregate semijoin RHS keeps `(test3cs.x)::text`.
    execute(&mut s, "BEGIN");
    execute(&mut s, "SET LOCAL enable_seqscan TO off");
    execute(&mut s, "SET LOCAL enable_material TO off");
    execute(&mut s, "SET LOCAL enable_hashjoin TO off");
    execute(&mut s, "SET LOCAL enable_mergejoin TO off");
    execute(&mut s, "SET LOCAL enable_hashagg TO off");
    let sort_semi = explain_text(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT count(*) FROM test1ci WHERE x COLLATE case_insensitive IN (SELECT x FROM test3cs)",
    );
    assert!(sort_semi.contains("Sort Key: ((test3cs.x)::text) COLLATE case_insensitive"), "missing Sort Key cast:\n{sort_semi}");
    assert!(sort_semi.contains("Index Cond: (x = (test3cs.x)::text)"), "missing Index Cond cast:\n{sort_semi}");
    execute(&mut s, "SET LOCAL enable_hashagg TO on");
    execute(&mut s, "SET LOCAL enable_sort TO off");
    let hash_semi = explain_text(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT count(*) FROM test1ci WHERE x COLLATE case_insensitive IN (SELECT x FROM test3cs)",
    );
    assert!(hash_semi.contains("Group Key: (test3cs.x)::text"), "missing Group Key cast:\n{hash_semi}");
    assert!(hash_semi.contains("Index Cond: (x = (test3cs.x)::text)"), "missing Index Cond cast:\n{hash_semi}");
    execute(&mut s, "ROLLBACK");

    // Lines 3472/3499: GROUP BY 1 ORDER BY t1.c COLLATE "C" keeps `Sort Key: t1.c COLLATE "C"`.
    for pwj in ["false", "true"] {
        execute(&mut s, &format!("SET enable_partitionwise_join TO {pwj}"));
        let p_plain = explain_text(
            &mut s,
            "EXPLAIN (COSTS OFF)
             SELECT t1.c, count(t2.c) FROM pagg_tab3 t1 JOIN pagg_tab3 t2 ON t1.c = t2.c
             GROUP BY 1 ORDER BY t1.c COLLATE \"C\"",
        );
        assert!(p_plain.contains("Sort Key: t1.c COLLATE \"C\""), "pwj={pwj} expected uncast Sort Key:\n{p_plain}");
        assert!(!p_plain.contains("((t1.c)::text) COLLATE \"C\""), "pwj={pwj} unexpected cast:\n{p_plain}");

        // Lines 3529/3562: GROUP BY t1.c COLLATE "C" ORDER BY t1.c COLLATE "C" keeps `((t1.c)::text) COLLATE "C"`.
        let p_cast = explain_text(
            &mut s,
            "EXPLAIN (COSTS OFF)
             SELECT t1.c COLLATE \"C\", count(t2.c) FROM pagg_tab3 t1 JOIN pagg_tab3 t2 ON t1.c = t2.c COLLATE \"C\"
             GROUP BY t1.c COLLATE \"C\" ORDER BY t1.c COLLATE \"C\"",
        );
        assert!(p_cast.contains("Sort Key: ((t1.c)::text) COLLATE \"C\""), "pwj={pwj} missing cast Sort Key:\n{p_cast}");
    }
}

#[test]
fn rangefuncs_whole_row_scan_prints_star() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE int8_tbl (q1 int8, q2 int8)",
        "INSERT INTO int8_tbl VALUES (123, 456)",
        "CREATE FUNCTION extractq2(t int8_tbl) RETURNS int8 AS $$ SELECT t.q2 $$ LANGUAGE sql IMMUTABLE",
        "CREATE FUNCTION extractq2_2(t int8_tbl) RETURNS table(ret1 int8) AS $$ SELECT extractq2(t) OFFSET 0 $$ LANGUAGE sql IMMUTABLE",
    ] {
        execute(&mut s, sql);
    }
    let p_star = explain_text(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF) SELECT x FROM int8_tbl, extractq2_2(int8_tbl) f(x)",
    );
    assert!(p_star.contains("Output: int8_tbl.*"), "expected int8_tbl.*:\n{p_star}");
    let p_cols = explain_text(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF) SELECT x FROM int8_tbl, extractq2(int8_tbl) f(x)",
    );
    assert!(p_cols.contains("Output: int8_tbl.q1, int8_tbl.q2"), "expected int8_tbl.q1, int8_tbl.q2:\n{p_cols}");
}

#[test]
fn merge_prunes_target_data_col_and_orders_empty_partitioned_target() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE src (a int, b int, c int, d int)",
        "CREATE TABLE tgt (a int, b int, c int)",
        "CREATE TABLE ref (ab int, cd int)",
        "CREATE TABLE pa_target (tid int) PARTITION BY LIST (tid)",
        "CREATE TABLE pa_targetp PARTITION OF pa_target FOR VALUES IN (1, 2)",
        "CREATE TABLE pa_source (sid int)",
    ] {
        execute(&mut s, sql);
    }
    let m1 = explain_text(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF)
         MERGE INTO tgt t
         USING (SELECT *, (SELECT count(*) FROM ref r WHERE r.ab = s.a + s.b AND r.cd = s.c - s.d) cnt FROM src s) s
         ON t.a = s.a AND t.b < s.cnt
         WHEN MATCHED AND t.c > s.cnt THEN
           UPDATE SET (b, c) = (SELECT s.b, s.cnt)",
    );
    assert!(m1.contains("Output: t.ctid, s.a, s.b, s.c, s.d, s.ctid"), "unexpected Hash Join Output:\n{m1}");
    assert!(m1.contains("Output: t.ctid, t.a, t.b"), "unexpected tgt Output:\n{m1}");

    execute(&mut s, "DROP TABLE pa_targetp");
    let m2 = explain_text(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF)
         MERGE INTO pa_target t USING pa_source s ON t.tid = s.sid
           WHEN NOT MATCHED THEN INSERT VALUES (s.sid)",
    );
    assert!(m2.contains("Output: s.sid, s.ctid, t.ctid"), "unexpected Hash Left Join Output:\n{m2}");
    assert!(m2.contains("Output: t.tid, t.ctid"), "unexpected dummy Result Output:\n{m2}");
}

#[test]
fn updatable_views_bug_17972_keeps_subquery_scan_above_gated_result() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE t1 (a int)",
        "CREATE VIEW v1 WITH (security_barrier = true) AS SELECT * FROM t1",
        "CREATE RULE v1_upd_rule AS ON UPDATE TO v1 DO INSTEAD UPDATE t1 SET a = NEW.a WHERE a = OLD.a",
        "CREATE VIEW v2 WITH (security_barrier = true) AS SELECT * FROM v1 WHERE EXISTS (SELECT 1)",
    ] {
        execute(&mut s, sql);
    }
    let plan = explain_text(&mut s, "EXPLAIN (COSTS OFF) UPDATE v2 SET a = 1");
    assert!(plan.contains("->  Subquery Scan on v1"), "expected Subquery Scan on v1:\n{plan}");
    assert!(plan.contains("One-Time Filter: (InitPlan 1).col1"), "expected One-Time Filter:\n{plan}");

    // Ensure rowtypes.out:1261 stays unchanged (no stray Subquery Scan over Result).
    let rt = explain_text(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF)
         WITH cte(c) AS MATERIALIZED (SELECT ROW(1, 2)),
              cte2(c) AS (SELECT * FROM cte)
         SELECT * FROM cte2 AS t
         WHERE (SELECT * FROM (SELECT c AS c1) s WHERE (SELECT (c1).f1 > 0)) IS NOT NULL",
    );
    assert!(!rt.contains("Subquery Scan"), "unexpected Subquery Scan in rowtypes query:\n{rt}");
}

#[test]
fn groupingsets_constant_sort_and_group_keys_match_pg18() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE int8_tbl (q1 int8, q2 int8)");
    execute(&mut s, "SET enable_hashagg = off");
    let p1 = explain_text(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF)
         SELECT * FROM (
           SELECT 1 AS x, q1, sum(q2) FROM int8_tbl i1 GROUP BY GROUPING SETS (1, 2)
         ) ss
         WHERE x = 1 AND q1 = 123",
    );
    assert!(p1.contains("Group Key: (1)"), "expected Group Key: (1):\n{p1}");
    assert!(p1.contains("Sort Key: (1)"), "expected Sort Key: (1):\n{p1}");

    execute(&mut s, "RESET enable_hashagg");
    let p2 = explain_text(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT 1 AS one GROUP BY rollup(one) ORDER BY one NULLS FIRST",
    );
    assert!(p2.contains("Sort Key: (1) NULLS FIRST"), "expected Sort Key: (1) NULLS FIRST:\n{p2}");
    assert!(p2.contains("Hash Key: 1"), "expected Hash Key: 1:\n{p2}");
}

#[test]
fn returning_join_prunes_unused_columns() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TEMP TABLE foo (f1 int, f2 text, f3 int, f4 bigint)",
        "CREATE RULE foo_del_rule AS ON DELETE TO foo DO INSTEAD UPDATE foo SET f2 = f2 || ' (deleted)', f3 = -1, f4 = -1 WHERE f1 = OLD.f1 RETURNING *",
    ] {
        execute(&mut s, sql);
    }
    let plan = explain_text(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF) DELETE FROM foo WHERE f1 = 4 RETURNING old.*, new.*, *",
    );
    assert!(plan.contains("f2 || ' (deleted)'::text"), "expected pruned assignment expr:\n{plan}");
    assert!(!plan.contains("Output: foo_1.f1, foo_1.f2, foo_1.f3, foo_1.f4"), "expected f3/f4 pruned from join scan:\n{plan}");
}

#[test]
fn misc_functions_checkpointer_memory_context_log_returns_true() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = Database::open_or_create(dir.path().join("cp.pga"), pgarbor::OpenOptions::default()).expect("file db");
    let mut s = session(&db, "main");
    let res = rows(
        &mut s,
        "SELECT pg_log_backend_memory_contexts(pid) FROM pg_stat_activity WHERE backend_type = 'checkpointer'",
    );
    assert_eq!(res, vec![vec![Datum::Bool(true)]]);
}
