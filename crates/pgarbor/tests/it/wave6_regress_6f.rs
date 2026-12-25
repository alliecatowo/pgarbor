//! Targeted integration tests for Wave 6F:
//! `join_hash`, `collate.icu.utf8`, `inherit`, and `select_parallel`.
use crate::support::{execute, rows, seen, session};
use pgarbor::Database;
use pgarbor_types::Datum;

fn explain(s: &mut pgarbor::Session, sql: &str) -> String {
    rows(s, sql)
        .into_iter()
        .map(|r| match &r[0] {
            Datum::Text(t) => t.clone(),
            _ => String::new(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn setup_tenk1_like(s: &mut pgarbor::Session, name: &str) {
    execute(
        s,
        &format!(
            "CREATE TABLE {name} (\
               unique1 int4, unique2 int4, two int4, four int4, ten int4, twenty int4, \
               hundred int4, thousand int4, twothousand int4, fivethous int4, tenthous int4, \
               odd int4, even int4, stringu1 name, stringu2 name, string4 name)"
        ),
    );
    execute(
        s,
        &format!(
            "INSERT INTO {name} \
             SELECT i, 9999 - i, i % 2, i % 4, i % 10, i % 20, i % 100, i % 1000, i % 2000, i % 5000, i, \
                    (i % 2) * 2, (i % 2) * 2 + 1, \
                    CASE WHEN i < 50 THEN 'XXAAAA' ELSE 'ZZZZZZ' END, \
                    'BBBB', 'CCCC' \
             FROM generate_series(0, 9999) i"
        ),
    );
    execute(s, &format!("CREATE UNIQUE INDEX {name}_unique1 ON {name} (unique1)"));
    execute(s, &format!("ANALYZE {name}"));
    execute(s, &format!("ALTER TABLE {name} SET (parallel_workers = 4)"));
}

#[test]
fn join_hash_parallel_oblivious_and_full_hash_and_subplans() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    let s = &mut s;

    execute(s, "CREATE TABLE simple AS SELECT generate_series(1, 20000) AS id, 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'::text AS t");
    execute(s, "CREATE TABLE extremely_skewed (id int, t text)");
    execute(s, "INSERT INTO extremely_skewed SELECT 42, 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa' FROM generate_series(1, 2)");
    execute(s, "ANALYZE simple");
    execute(s, "ANALYZE extremely_skewed");
    execute(s, "UPDATE pg_class SET relpages = 167, reltuples = 2 WHERE relname = 'extremely_skewed'");
    execute(s, "ALTER TABLE simple SET (parallel_workers = 2)");
    execute(s, "SET parallel_setup_cost = 0");
    execute(s, "SET parallel_tuple_cost = 0");
    execute(s, "SET min_parallel_table_scan_size = 0");
    execute(s, "SET max_parallel_workers_per_gather = 2");

    execute(s, "SET enable_parallel_hash = off");
    let plan = explain(s, "EXPLAIN (COSTS OFF) SELECT count(*) FROM simple r JOIN extremely_skewed s USING (id)");
    assert!(
        plan.contains("Aggregate\n  ->  Gather\n        Workers Planned: 2\n        ->  Hash Join"),
        "got:\n{plan}"
    );
    assert!(plan.contains("->  Hash\n") && plan.contains("->  Seq Scan on extremely_skewed s"), "got:\n{plan}");
    assert!(!plan.contains("Partial Aggregate"), "unexpected partial agg:\n{plan}");

    execute(s, "SET enable_parallel_hash = on");
    let full_plan = explain(s, "EXPLAIN (COSTS OFF) SELECT count(*) FROM simple r FULL OUTER JOIN simple s USING (id)");
    assert!(full_plan.contains("Parallel Hash Full Join"), "got:\n{full_plan}");
    assert_eq!(seen(s, "SELECT count(*) FROM simple r FULL OUTER JOIN simple s USING (id)"), "20000");
    assert_eq!(seen(s, "SELECT count(*) FROM simple r FULL OUTER JOIN simple s ON (r.id = 0 - s.id)"), "40000");

    // Verify HashJoin inner_keys subplans attach to Hash and Seq Scan Output uses tableoid.
    execute(s, "RESET parallel_setup_cost; RESET parallel_tuple_cost; RESET min_parallel_table_scan_size; RESET max_parallel_workers_per_gather");
    execute(s, "BEGIN");
    execute(s, "SET LOCAL enable_sort = OFF");
    execute(s, "SET LOCAL from_collapse_limit = 1");
    execute(s, "CREATE TABLE hjtest_1 (a text, b int, id int, c bool)");
    execute(s, "CREATE TABLE hjtest_2 (a bool, id int, b text, c int)");
    let hj_plan = explain(
        s,
        "EXPLAIN (COSTS OFF, VERBOSE) \
         SELECT hjtest_1.a a1, hjtest_2.a a2, hjtest_1.tableoid::regclass t1, hjtest_2.tableoid::regclass t2 \
         FROM hjtest_1, hjtest_2 \
         WHERE hjtest_1.id = (SELECT 1 WHERE hjtest_2.id = 1) \
           AND (SELECT hjtest_1.b * 5) = (SELECT hjtest_2.c * 5) \
           AND (SELECT hjtest_1.b * 5) < 50 \
           AND (SELECT hjtest_2.c * 5) < 55 \
           AND hjtest_1.a <> hjtest_2.b",
    );
    assert!(hj_plan.contains("hjtest_1.tableoid"), "expected hjtest_1.tableoid:\n{hj_plan}");
    assert!(hj_plan.contains("hjtest_2.tableoid"), "expected hjtest_2.tableoid:\n{hj_plan}");
    assert!(!hj_plan.contains("'::oid"), "unexpected constant oid in Output:\n{hj_plan}");
    let hash_pos = hj_plan.find("->  Hash\n").unwrap_or_else(|| panic!("Hash node missing in:\n{hj_plan}"));
    let sub1_pos = hj_plan.find("SubPlan 1\n").expect("SubPlan 1");
    let sub2_pos = hj_plan.find("SubPlan 2\n").expect("SubPlan 2");
    assert!(sub1_pos > hash_pos && sub1_pos < sub2_pos, "expected SubPlan 1 under Hash before SubPlan 2:\n{hj_plan}");
    execute(s, "ROLLBACK");
}

#[test]
fn collate_icu_hash_cond_semijoin_having_partitionwise_and_virtual_col() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    let s = &mut s;

    execute(s, "CREATE COLLATION case_insensitive (provider = icu, locale = 'und-u-ks-level2', deterministic = false)");
    execute(s, "CREATE COLLATION case_sensitive (provider = icu, locale = 'und-u-ks-level3', deterministic = true)");
    execute(s, "CREATE TABLE test3cs (x text COLLATE case_sensitive)");
    execute(s, "CREATE TABLE test1ci (x text COLLATE case_insensitive)");
    execute(s, "CREATE TABLE test3ci (x text COLLATE case_insensitive)");
    execute(s, "INSERT INTO test3cs VALUES ('abc'), ('ABC'), ('def'), ('ghi')");
    execute(s, "INSERT INTO test1ci VALUES ('abc'), ('def'), ('ghi')");
    execute(s, "INSERT INTO test3ci VALUES ('abc'), ('ABC'), ('def'), ('ghi')");

    // Remove redundant ::text cast on left operand of Hash Cond.
    execute(s, "BEGIN");
    execute(s, "SET LOCAL enable_mergejoin = off");
    let cond_plan = explain(
        s,
        "EXPLAIN (COSTS OFF) SELECT t1.* FROM test3cs t1 \
         LEFT JOIN (SELECT DISTINCT x FROM test3cs) t2 ON t1.x = t2.x COLLATE case_insensitive ORDER BY 1",
    );
    assert!(cond_plan.contains("Hash Cond: (t1.x = (test3cs.x)::text)"), "got:\n{cond_plan}");
    execute(s, "ROLLBACK");

    // Parameterized index lookup on collated column in unique-ified semi-join.
    execute(s, "CREATE INDEX test1ci_x_idx ON test1ci (x)");
    execute(s, "CREATE INDEX test3cs_x_idx ON test3cs (x)");
    execute(s, "BEGIN");
    execute(s, "SET LOCAL enable_seqscan = off");
    execute(s, "SET LOCAL enable_material = off");
    execute(s, "SET LOCAL enable_hashjoin = off");
    execute(s, "SET LOCAL enable_mergejoin = off");
    execute(s, "SET LOCAL enable_hashagg = off");
    let semi_plan = explain(
        s,
        "EXPLAIN (COSTS OFF) SELECT count(*) FROM test1ci WHERE x COLLATE case_insensitive IN (SELECT x FROM test3cs)",
    );
    assert!(semi_plan.contains("->  Unique\n"), "expected Unique:\n{semi_plan}");
    assert!(semi_plan.contains("Index Cond: (x = (test3cs.x)::text)"), "expected parameterized index cond:\n{semi_plan}");
    assert_eq!(seen(s, "SELECT count(*) FROM test1ci WHERE x COLLATE case_insensitive IN (SELECT x FROM test3cs)"), "3");
    execute(s, "ROLLBACK");

    // CASE and One-Time Filter HAVING clauses choose HashAggregate.
    let case_plan = explain(
        s,
        "EXPLAIN (COSTS OFF) SELECT x, count(*) FROM test3ci GROUP BY x \
         HAVING (CASE x WHEN 'abc' COLLATE case_insensitive THEN true ELSE false END)",
    );
    assert!(case_plan.starts_with("HashAggregate\n"), "got:\n{case_plan}");
    let otf_plan = explain(
        s,
        "EXPLAIN (COSTS OFF) SELECT x, count(*) FROM test3ci GROUP BY x \
         HAVING current_setting('server_version') = 'abc' COLLATE case_sensitive",
    );
    assert!(otf_plan.starts_with("HashAggregate\n"), "got:\n{otf_plan}");

    // Partitionwise aggregation collation matching + MCV collation equality in join_size.
    execute(s, "SET enable_partitionwise_aggregate = true");
    execute(s, "SET enable_partitionwise_join = true");
    execute(s, "CREATE TABLE pagg_tab3 (c text COLLATE case_insensitive, b text COLLATE case_insensitive) PARTITION BY LIST (c COLLATE \"C\")");
    execute(s, "CREATE TABLE pagg_tab3_p1 PARTITION OF pagg_tab3 FOR VALUES IN ('a', 'b')");
    execute(s, "CREATE TABLE pagg_tab3_p2 PARTITION OF pagg_tab3 FOR VALUES IN ('B', 'A')");
    execute(s, "INSERT INTO pagg_tab3 (c, b) SELECT substr('abAB', (i % 4) + 1, 1), substr('abAB', (i % 2) + 1, 1) FROM generate_series(0, 19) i");
    execute(s, "ANALYZE pagg_tab3");
    execute(s, "CREATE TABLE pagg_tab4 (c text COLLATE case_insensitive, b text COLLATE case_insensitive) PARTITION BY LIST (b COLLATE \"C\")");
    execute(s, "CREATE TABLE pagg_tab4_p1 PARTITION OF pagg_tab4 FOR VALUES IN ('a', 'b')");
    execute(s, "CREATE TABLE pagg_tab4_p2 PARTITION OF pagg_tab4 FOR VALUES IN ('B', 'A')");
    execute(s, "INSERT INTO pagg_tab4 (b, c) SELECT substr('abAB', (i % 4) + 1, 1), substr('abAB', (i % 2) + 1, 1) FROM generate_series(0, 11) i");
    execute(s, "ANALYZE pagg_tab4");

    let pw_ok = explain(
        s,
        "EXPLAIN (COSTS OFF) SELECT t1.c COLLATE \"C\", count(t2.c) \
         FROM pagg_tab3 t1 JOIN pagg_tab3 t2 ON t1.c = t2.c COLLATE \"C\" \
         GROUP BY t1.c COLLATE \"C\" ORDER BY t1.c COLLATE \"C\"",
    );
    assert!(pw_ok.contains("->  Append\n") && !pw_ok.contains("Finalize HashAggregate"), "got:\n{pw_ok}");

    let p34_plan = explain(
        s,
        "EXPLAIN (COSTS OFF) SELECT t1.c, count(t2.c) \
         FROM pagg_tab3 t1 JOIN pagg_tab4 t2 ON t1.c = t2.c AND t1.c = t2.b \
         GROUP BY 1 ORDER BY t1.c COLLATE \"C\"",
    );
    assert!(p34_plan.contains("->  HashAggregate\n"), "got:\n{p34_plan}");
    assert_eq!(
        seen(
            s,
            "SELECT t1.c, count(t2.c) FROM pagg_tab3 t1 JOIN pagg_tab4 t2 \
             ON t1.c = t2.c AND t1.c = t2.b GROUP BY 1 ORDER BY t1.c COLLATE \"C\""
        ),
        "A|60; B|60"
    );

    // Virtual generated column carries its declared collation ("C") rather than its generation expr's.
    execute(s, "CREATE TABLE t5 (a int, b text COLLATE \"C\", c text COLLATE \"C\" GENERATED ALWAYS AS (b COLLATE case_insensitive))");
    execute(s, "INSERT INTO t5 (a, b) VALUES (1, 'D1'), (2, 'D2'), (3, 'd1')");
    assert_eq!(seen(s, "SELECT a, b, c FROM t5 ORDER BY c ASC, a ASC"), "1|D1|D1; 2|D2|D2; 3|d1|d1");
}

#[test]
fn inherit_dummy_update_rowtype_fold_and_index_cond_relabel() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    let s = &mut s;

    execute(s, "CREATE TABLE some_tab (a int, b int)");
    execute(s, "CREATE TABLE some_tab_child () INHERITS (some_tab)");
    let upd_plan = explain(s, "EXPLAIN (VERBOSE, COSTS OFF) UPDATE some_tab SET a = a + 1 WHERE false");
    assert!(upd_plan.contains("Output: (some_tab.a + 1), NULL::oid, NULL::tid"), "got:\n{upd_plan}");

    execute(s, "CREATE TABLE base_t (i integer)");
    execute(s, "CREATE TABLE derived_t () INHERITS (base_t)");
    execute(s, "CREATE TABLE more_derived_t (LIKE derived_t, b int) INHERITS (derived_t)");
    let fold_plan = explain(s, "EXPLAIN (VERBOSE ON, COSTS OFF) SELECT (1, 2)::more_derived_t::derived_t::base_t");
    assert!(fold_plan.contains("Output: '(1)'::base_t"), "got:\n{fold_plan}");

    execute(s, "CREATE TABLE parted_minmax (a int, b varchar(16)) PARTITION BY RANGE (a)");
    execute(s, "CREATE TABLE parted_minmax1 PARTITION OF parted_minmax FOR VALUES FROM (1) TO (10)");
    execute(s, "CREATE INDEX parted_minmax1i ON parted_minmax1 (a, b)");
    execute(s, "INSERT INTO parted_minmax VALUES (1, '12345')");
    let mm_plan = explain(s, "EXPLAIN (COSTS OFF) SELECT min(a), max(a) FROM parted_minmax WHERE b = '12345'");
    assert!(mm_plan.contains("Index Cond: ((a IS NOT NULL) AND (b = '12345'::text))"), "got:\n{mm_plan}");
}

#[test]
fn select_parallel_union_all_gather_merge_debug_and_stats() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    let s = &mut s;

    let before_to_launch: i64 = match &rows(s, "SELECT parallel_workers_to_launch FROM pg_stat_database WHERE datname = current_database()")[0][0] {
        Datum::Int8(n) => *n,
        other => panic!("unexpected datum: {other:?}"),
    };
    let before_launched: i64 = match &rows(s, "SELECT parallel_workers_launched FROM pg_stat_database WHERE datname = current_database()")[0][0] {
        Datum::Int8(n) => *n,
        other => panic!("unexpected datum: {other:?}"),
    };

    setup_tenk1_like(s, "tenk1");
    execute(s, "SET parallel_setup_cost = 0");
    execute(s, "SET parallel_tuple_cost = 0");
    execute(s, "SET min_parallel_table_scan_size = 0");
    execute(s, "SET max_parallel_workers_per_gather = 4");

    // Non-driving UNION ALL must not run under Parallel Append.
    execute(
        s,
        "CREATE FUNCTION sp_test_func() RETURNS SETOF text AS \
         $$ SELECT 'foo'::varchar UNION ALL SELECT 'bar'::varchar $$ LANGUAGE sql STABLE",
    );
    assert_eq!(seen(s, "SELECT sp_test_func() ORDER BY 1"), "bar; foo");

    // Finalize GroupAggregate -> Gather Merge -> Partial GroupAggregate -> Sort.
    execute(s, "SET enable_hashagg = false");
    let gm_plan = explain(s, "EXPLAIN (COSTS OFF) SELECT count(*) FROM tenk1 GROUP BY twenty");
    assert!(
        gm_plan.contains("Finalize GroupAggregate")
            && gm_plan.contains("Gather Merge")
            && gm_plan.contains("Partial GroupAggregate"),
        "got:\n{gm_plan}"
    );
    execute(s, "RESET enable_hashagg");

    // debug_parallel_query = 1 prefers parallel_safe serial Index Scan wrapped in Single Copy Gather.
    execute(s, "BEGIN");
    execute(s, "SET LOCAL debug_parallel_query = 1");
    let dbg_plan = explain(s, "EXPLAIN (COSTS OFF) SELECT stringu1::int2 FROM tenk1 WHERE unique1 = 1");
    assert!(dbg_plan.contains("Workers Planned: 1"), "got:\n{dbg_plan}");
    assert!(dbg_plan.contains("Single Copy: true"), "got:\n{dbg_plan}");
    assert!(dbg_plan.contains("->  Index Scan using tenk1_unique1 on tenk1"), "got:\n{dbg_plan}");
    let err = s
        .simple_query("SELECT (stringu1 || repeat('abcd', 50))::int2 FROM tenk1 WHERE unique1 = 1")
        .unwrap_err();
    assert_eq!(err.context.as_deref(), Some("parallel worker"));
    execute(s, "ROLLBACK");

    // pg_stat_database parallel worker counters advance after parallel execution.
    assert_eq!(seen(s, "SELECT count(*) FROM tenk1"), "10000");
    execute(s, "SELECT pg_stat_force_next_flush()");
    let after_to_launch: i64 = match &rows(s, "SELECT parallel_workers_to_launch FROM pg_stat_database WHERE datname = current_database()")[0][0] {
        Datum::Int8(n) => *n,
        other => panic!("unexpected datum: {other:?}"),
    };
    let after_launched: i64 = match &rows(s, "SELECT parallel_workers_launched FROM pg_stat_database WHERE datname = current_database()")[0][0] {
        Datum::Int8(n) => *n,
        other => panic!("unexpected datum: {other:?}"),
    };
    assert!(after_to_launch > before_to_launch, "{after_to_launch} <= {before_to_launch}");
    assert!(after_launched > before_launched, "{after_launched} <= {before_launched}");
}
