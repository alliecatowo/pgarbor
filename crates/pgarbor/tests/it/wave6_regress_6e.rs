//! Targeted tests for PG 18.7 regression lane 6E: `incremental_sort`, `groupingsets`, `aggregates`, and `with`.
use crate::support;
use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn plan(s: &mut Session, sql: &str) -> Vec<String> {
    rows(s, &format!("EXPLAIN (COSTS OFF) {sql}"))
        .into_iter()
        .map(|row| match row.first() {
            Some(Datum::Text(line)) => line.trim().to_string(),
            other => format!("{other:?}"),
        })
        .collect()
}

fn plan_verbose(s: &mut Session, sql: &str) -> Vec<String> {
    rows(s, &format!("EXPLAIN (COSTS OFF, VERBOSE) {sql}"))
        .into_iter()
        .map(|row| match row.first() {
            Some(Datum::Text(line)) => line.trim().to_string(),
            other => format!("{other:?}"),
        })
        .collect()
}

fn setup_tenk1(s: &mut Session) {
    execute(
        s,
        "CREATE TABLE tenk1 (
            unique1 int4, unique2 int4, two int4, four int4, ten int4, twenty int4,
            hundred int4, thousand int4, twothousand int4, fivethous int4, tenthous int4,
            odd int4, even int4, stringu1 name, stringu2 name, string4 name
        )",
    );
    execute(
        s,
        "INSERT INTO tenk1
         SELECT i, (i * 7919) % 10000, i % 2, i % 4, i % 10, i % 20, i % 100, i % 1000,
                i % 2000, i % 5000, i, (i % 100) * 2 + 1, (i % 100) * 2,
                'S' || lpad(i::text, 5, '0'),
                'T' || lpad(((i * 31) % 10000)::text, 5, '0'),
                'U' || (i % 4)::text
         FROM generate_series(0, 9999) i",
    );
    execute(s, "CREATE UNIQUE INDEX tenk1_unique1 ON tenk1(unique1)");
    execute(s, "CREATE UNIQUE INDEX tenk1_unique2 ON tenk1(unique2)");
    execute(s, "CREATE INDEX tenk1_hundred ON tenk1(hundred)");
    execute(s, "CREATE INDEX tenk1_thous_tenthous ON tenk1(thousand, tenthous)");
    execute(s, "VACUUM ANALYZE tenk1");
}

#[test]
fn incremental_sort_parallel_lateral_and_collate_c() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    setup_tenk1(&mut s);

    for setting in [
        "enable_hashagg = off",
        "enable_seqscan = off",
        "enable_incremental_sort = off",
        "parallel_tuple_cost = 0",
        "parallel_setup_cost = 0",
        "min_parallel_table_scan_size = 0",
        "min_parallel_index_scan_size = 0",
    ] {
        execute(&mut s, &format!("SET {setting}"));
    }

    assert_eq!(
        plan(
            &mut s,
            "SELECT DISTINCT sub.unique1, stringu1
             FROM tenk1, LATERAL (SELECT tenk1.unique1 FROM generate_series(1, 1000)) AS sub",
        ),
        [
            "Unique",
            "->  Nested Loop",
            "->  Gather Merge",
            "Workers Planned: 2",
            "->  Sort",
            "Sort Key: tenk1.unique1, tenk1.stringu1",
            "->  Parallel Index Scan using tenk1_unique1 on tenk1",
            "->  Function Scan on generate_series",
        ]
    );

    assert_eq!(
        plan(
            &mut s,
            "SELECT DISTINCT sub.unique1, md5(stringu1)
             FROM tenk1, LATERAL (SELECT tenk1.unique1 FROM generate_series(1, 1000)) AS sub",
        ),
        [
            "Unique",
            "->  Nested Loop",
            "->  Gather Merge",
            "Workers Planned: 2",
            "->  Sort",
            "Sort Key: tenk1.unique1, (md5((tenk1.stringu1)::text)) COLLATE \"C\"",
            "->  Parallel Index Scan using tenk1_unique1 on tenk1",
            "->  Function Scan on generate_series",
        ]
    );

    assert_eq!(
        plan(
            &mut s,
            "SELECT sub.unique1, md5(stringu1)
             FROM tenk1, LATERAL (SELECT tenk1.unique1 FROM generate_series(1, 1000)) AS sub
             ORDER BY 1, 2",
        ),
        [
            "Nested Loop",
            "->  Gather Merge",
            "Workers Planned: 2",
            "->  Sort",
            "Sort Key: tenk1.unique1, (md5((tenk1.stringu1)::text)) COLLATE \"C\"",
            "->  Parallel Index Scan using tenk1_unique1 on tenk1",
            "->  Function Scan on generate_series",
        ]
    );

    assert_eq!(
        plan(
            &mut s,
            "SELECT DISTINCT unique1, (SELECT t.unique1 FROM tenk1 WHERE tenk1.unique1 = t.unique1)
             FROM tenk1 t, generate_series(1, 1000)",
        ),
        [
            "Unique",
            "->  Sort",
            "Sort Key: t.unique1, ((SubPlan 1))",
            "->  Gather",
            "Workers Planned: 2",
            "->  Nested Loop",
            "->  Parallel Index Only Scan using tenk1_unique1 on tenk1 t",
            "->  Function Scan on generate_series",
            "SubPlan 1",
            "->  Index Only Scan using tenk1_unique1 on tenk1",
            "Index Cond: (unique1 = t.unique1)",
        ]
    );

    assert_eq!(
        plan(
            &mut s,
            "SELECT unique1, (SELECT t.unique1 FROM tenk1 WHERE tenk1.unique1 = t.unique1)
             FROM tenk1 t, generate_series(1, 1000)
             ORDER BY 1, 2",
        ),
        [
            "Sort",
            "Sort Key: t.unique1, ((SubPlan 1))",
            "->  Gather",
            "Workers Planned: 2",
            "->  Nested Loop",
            "->  Parallel Index Only Scan using tenk1_unique1 on tenk1 t",
            "->  Function Scan on generate_series",
            "SubPlan 1",
            "->  Index Only Scan using tenk1_unique1 on tenk1",
            "Index Cond: (unique1 = t.unique1)",
        ]
    );

    assert_eq!(
        plan(
            &mut s,
            "SELECT DISTINCT sub.unique1, stringu1 || random()::text
             FROM tenk1, LATERAL (SELECT tenk1.unique1 FROM generate_series(1, 1000)) AS sub",
        ),
        [
            "Unique",
            "->  Sort",
            "Sort Key: tenk1.unique1, (((tenk1.stringu1)::text || (random())::text)) COLLATE \"C\"",
            "->  Gather",
            "Workers Planned: 2",
            "->  Nested Loop",
            "->  Parallel Index Scan using tenk1_unique1 on tenk1",
            "->  Function Scan on generate_series",
        ]
    );

    assert_eq!(
        plan(
            &mut s,
            "SELECT sub.unique1, stringu1 || random()::text
             FROM tenk1, LATERAL (SELECT tenk1.unique1 FROM generate_series(1, 1000)) AS sub
             ORDER BY 1, 2",
        ),
        [
            "Sort",
            "Sort Key: tenk1.unique1, (((tenk1.stringu1)::text || (random())::text)) COLLATE \"C\"",
            "->  Gather",
            "Workers Planned: 2",
            "->  Nested Loop",
            "->  Parallel Index Scan using tenk1_unique1 on tenk1",
            "->  Function Scan on generate_series",
        ]
    );

    execute(&mut s, "SET enable_incremental_sort = on");
    let inc = plan(
        &mut s,
        "SELECT DISTINCT sub.unique1, md5(stringu1)
         FROM tenk1, LATERAL (SELECT tenk1.unique1 FROM generate_series(1, 1000)) AS sub",
    );
    assert!(inc.contains(&"->  Incremental Sort".to_string()), "{inc:?}");
    assert!(inc.contains(&"Presorted Key: tenk1.unique1".to_string()), "{inc:?}");
    assert!(
        inc.contains(&"Sort Key: tenk1.unique1, (md5((tenk1.stringu1)::text)) COLLATE \"C\"".to_string()),
        "{inc:?}"
    );
}

#[test]
fn groupingsets_casted_keys_minmax_presorted_and_dependent_keys() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    setup_tenk1(&mut s);
    execute(&mut s, "CREATE TABLE int8_tbl (q1 int8, q2 int8)");
    execute(
        &mut s,
        "INSERT INTO int8_tbl VALUES (123, 456), (123, 4567890123456789), \
         (4567890123456789, 123), (4567890123456789, 4567890123456789), \
         (4567890123456789, -4567890123456789)",
    );

    // GRP 1: bit-reinterpreting int4 -> oid cast keeps parenthesization and explicit Sort.
    execute(&mut s, "SET enable_hashagg = off");
    assert_eq!(
        plan(
            &mut s,
            "SELECT x, y FROM (SELECT unique1::oid AS x, unique2 AS y FROM tenk1) AS t
             WHERE x::integer = 1
             GROUP BY GROUPING SETS (x, y)
             ORDER BY 1, 2",
        ),
        [
            "Sort",
            "Sort Key: ((tenk1.unique1)::oid), tenk1.unique2",
            "->  GroupAggregate",
            "Group Key: ((tenk1.unique1)::oid)",
            "Sort Key: tenk1.unique2",
            "Group Key: tenk1.unique2",
            "->  Sort",
            "Sort Key: ((tenk1.unique1)::oid)",
            "->  Index Scan using tenk1_unique1 on tenk1",
            "Index Cond: (((unique1)::oid)::integer = 1)",
        ]
    );

    // GRP 4 & GRP 5: GROUPING() without aggrefs prints GroupAggregate when sorted.
    let grp4 = plan_verbose(
        &mut s,
        "SELECT grouping(ss.x)
         FROM int8_tbl i1
         CROSS JOIN LATERAL (SELECT (SELECT i1.q1) AS x) ss
         GROUP BY ss.x",
    );
    assert_eq!(grp4[0], "GroupAggregate", "{grp4:?}");
    let grp5 = plan_verbose(
        &mut s,
        "SELECT (SELECT grouping(ss.x))
         FROM int8_tbl i1
         CROSS JOIN LATERAL (SELECT (SELECT i1.q1) AS x) ss
         GROUP BY ss.x",
    );
    assert_eq!(grp5[0], "GroupAggregate", "{grp5:?}");

    // GRP 7: single sorted rollup exposes shortest-set ordering for Incremental Sort above.
    assert_eq!(
        plan(
            &mut s,
            "SELECT * FROM (VALUES (1,1,10),(1,1,11),(1,2,12),(1,2,13),(1,3,14),\
                                   (2,3,15),(3,3,16),(3,4,17),(4,1,18),(4,1,19)) v(a,b,v)
             GROUP BY GROUPING SETS((a,b,v),(v))
             ORDER BY v,b,a",
        ),
        [
            "Incremental Sort",
            "Sort Key: \"*VALUES*\".column3, \"*VALUES*\".column2, \"*VALUES*\".column1",
            "Presorted Key: \"*VALUES*\".column3",
            "->  GroupAggregate",
            "Group Key: \"*VALUES*\".column3, \"*VALUES*\".column2, \"*VALUES*\".column1",
            "Group Key: \"*VALUES*\".column3",
            "->  Sort",
            "Sort Key: \"*VALUES*\".column3, \"*VALUES*\".column2, \"*VALUES*\".column1",
            "->  Values Scan on \"*VALUES*\"",
        ]
    );
    execute(&mut s, "RESET enable_hashagg");

    // GRP 6: min/max optimization applies with GROUP BY ().
    assert_eq!(
        plan(&mut s, "SELECT min(unique1) FROM tenk1 GROUP BY ()"),
        [
            "Result",
            "InitPlan 1",
            "->  Limit",
            "->  Index Only Scan using tenk1_unique1 on tenk1",
            "Index Cond: (unique1 IS NOT NULL)",
        ]
    );

    // GRP 8: functionally dependent output column d is omitted from Hash Key.
    execute(&mut s, "CREATE TEMP TABLE gstest3 (a integer, b integer, c integer, d integer)");
    execute(&mut s, "INSERT INTO gstest3 VALUES (1,1,1,1),(2,2,2,2)");
    execute(&mut s, "ALTER TABLE gstest3 ADD PRIMARY KEY (a)");
    assert_eq!(
        plan(
            &mut s,
            "SELECT a, d, grouping(a,b,c) FROM gstest3 GROUP BY GROUPING SETS ((a,b), (a,c))",
        ),
        [
            "HashAggregate",
            "Hash Key: a, b",
            "Hash Key: a, c",
            "->  Seq Scan on gstest3",
        ]
    );
}

#[test]
fn aggregates_minmax_deparse_collation_and_parallel_combining() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    setup_tenk1(&mut s);
    execute(&mut s, "CREATE TABLE int4_tbl (f1 int4)");
    execute(&mut s, "INSERT INTO int4_tbl VALUES (0), (123456), (-123456), (2147483647), (-2147483647)");
    execute(&mut s, "CREATE TABLE varchar_tbl (f1 varchar(4))");
    execute(&mut s, "INSERT INTO varchar_tbl VALUES ('a'), ('ab'), ('abcd'), ('abcd')");

    // AGG 1: max(100) uses Seq Scan under Result InitPlan 1.
    assert_eq!(
        plan(&mut s, "SELECT max(100) FROM tenk1"),
        [
            "Result",
            "InitPlan 1",
            "->  Limit",
            "->  Result",
            "One-Time Filter: (100 IS NOT NULL)",
            "->  Seq Scan on tenk1",
        ]
    );

    // AGG 2: distinct min(t1.f1) with outer equality uses minmax Limit -> Seq Scan.
    execute(&mut s, "SET enable_sort = off");
    let agg2 = plan(
        &mut s,
        "SELECT f1, (SELECT DISTINCT min(t1.f1) FROM int4_tbl t1 WHERE t1.f1 = t0.f1) FROM int4_tbl t0",
    );
    assert!(agg2.contains(&"->  Limit".to_string()), "{agg2:?}");
    assert!(
        agg2.contains(&"Filter: ((f1 IS NOT NULL) AND (f1 = t0.f1))".to_string()),
        "{agg2:?}"
    );
    assert_eq!(
        rows(
            &mut s,
            "SELECT f1, (SELECT DISTINCT min(t1.f1) FROM int4_tbl t1 WHERE t1.f1 = t0.f1)
             FROM int4_tbl t0 ORDER BY 1",
        )
        .len(),
        5
    );
    execute(&mut s, "RESET enable_sort");

    // AGG 3: composite array constant keeps avg_rec[] type instead of record[].
    execute(&mut s, "CREATE TYPE avg_rec AS (x numeric)");
    execute(&mut s, "CREATE TEMP TABLE t_having (id int, a avg_rec)");
    execute(
        &mut s,
        "INSERT INTO t_having VALUES (1, row(1.0)::avg_rec), (2, row(1.00)::avg_rec), (3, row(2)::avg_rec)",
    );
    assert_eq!(
        plan(
            &mut s,
            "SELECT a, count(*) FROM t_having GROUP BY a HAVING a *= ANY (ARRAY[row(1.0)::avg_rec])",
        ),
        [
            "HashAggregate",
            "Group Key: a",
            "Filter: (a *= ANY ('{(1.0)}'::avg_rec[]))",
            "->  Seq Scan on t_having",
        ]
    );

    // AGG 4: merged USING column in viewdef GROUP BY has no outer parens.
    execute(&mut s, "CREATE TEMP TABLE t1 (f1 int4, f2 int4)");
    execute(&mut s, "CREATE TEMP TABLE t2 (f1 int8, f2 int8)");
    execute(&mut s, "CREATE VIEW v1 AS SELECT f1::int AS f1 FROM t1 LEFT JOIN t2 USING (f1) GROUP BY f1");
    let viewdef = rows(&mut s, "SELECT pg_get_viewdef('v1')");
    assert_eq!(
        viewdef,
        vec![vec![Datum::Text(
            " SELECT (f1)::integer AS f1\n   FROM (t1\n     LEFT JOIN t2 USING (f1))\n  GROUP BY f1;"
                .to_string()
        )]]
    );

    // AGG 5: relabeled bare column Sort Key omits parens.
    assert_eq!(
        plan(&mut s, "SELECT string_agg(DISTINCT f1, ',') FILTER (WHERE length(f1) > 1) FROM varchar_tbl"),
        [
            "Aggregate",
            "->  Sort",
            "Sort Key: f1",
            "->  Seq Scan on varchar_tbl",
        ]
    );

    // AGG 8: hypothetical-set collation mismatch caret points at COLLATE.
    let bad_sql =
        "SELECT rank('adam'::text COLLATE \"C\") WITHIN GROUP (ORDER BY x COLLATE \"POSIX\") FROM (VALUES ('fred'),('jim')) v(x)";
    let err = s.simple_query(bad_sql).map(|_| ()).unwrap_err();
    assert!(err.message.contains("collation mismatch"), "{}", err.message);
    assert_eq!(
        err.position,
        bad_sql.find("COLLATE \"POSIX\"").map(|i| (i + 1) as u32),
        "err={err:?}"
    );

    // AGG 6: parallel string_agg / bytea string_agg / array_agg in v_pagg_test.
    execute(&mut s, "CREATE TABLE pagg_test (x int, y int)");
    execute(
        &mut s,
        "INSERT INTO pagg_test SELECT (CASE x % 4 WHEN 1 THEN NULL ELSE x END), x % 10 FROM generate_series(1, 5000) x",
    );
    execute(
        &mut s,
        "CREATE VIEW v_pagg_test AS
         SELECT y, min(t) AS tmin, max(t) AS tmax, count(DISTINCT t) AS tndistinct
         FROM (
           SELECT y, unnest(regexp_split_to_array(a1.t, ','))::int AS t
           FROM (
             SELECT y, string_agg(x::text, ',') AS t, string_agg(x::text::bytea, ',') AS b,
                    array_agg(x) AS a, array_agg(ARRAY[x]) AS aa
             FROM pagg_test GROUP BY y
           ) a1
         ) a2
         GROUP BY y",
    );
    for setting in [
        "parallel_setup_cost = 0",
        "parallel_tuple_cost = 0",
        "parallel_leader_participation = 0",
        "min_parallel_table_scan_size = 0",
        "max_parallel_workers_per_gather = 2",
    ] {
        execute(&mut s, &format!("SET {setting}"));
    }
    let agg6 = plan(&mut s, "SELECT * FROM v_pagg_test ORDER BY y");
    assert!(agg6.contains(&"->  Finalize HashAggregate".to_string()), "{agg6:?}");
    assert!(agg6.contains(&"->  Partial HashAggregate".to_string()), "{agg6:?}");
    assert_eq!(rows(&mut s, "SELECT * FROM v_pagg_test ORDER BY y").len(), 10);

    // AGG 9: user-defined parallel-safe STRICT combinefunc returning NULL.
    execute(&mut s, "BEGIN");
    execute(
        &mut s,
        "CREATE FUNCTION balkifnull(int8, int8)
         RETURNS int8 PARALLEL SAFE STRICT LANGUAGE plpgsql AS $$
         BEGIN
             IF $1 IS NULL THEN
                 RAISE 'erroneously called with NULL argument';
             END IF;
             RETURN NULL;
         END$$",
    );
    execute(
        &mut s,
        "CREATE AGGREGATE balk(int4) (
             SFUNC = int4_sum(int8, int4),
             STYPE = int8,
             COMBINEFUNC = balkifnull(int8, int8),
             PARALLEL = SAFE,
             INITCOND = '0'
         )",
    );
    execute(&mut s, "ALTER TABLE tenk1 SET (parallel_workers = 4)");
    execute(&mut s, "SET LOCAL parallel_setup_cost = 0");
    execute(&mut s, "SET LOCAL max_parallel_workers_per_gather = 4");
    assert_eq!(
        plan(&mut s, "SELECT balk(hundred) FROM tenk1"),
        [
            "Finalize Aggregate",
            "->  Gather",
            "Workers Planned: 4",
            "->  Partial Aggregate",
            "->  Parallel Index Only Scan using tenk1_hundred on tenk1",
        ]
    );
    assert_eq!(rows(&mut s, "SELECT balk(hundred) FROM tenk1"), vec![vec![Datum::Null]]);
    execute(&mut s, "ROLLBACK");

    // AGG 10 & AGG 11: parallel two-phase aggregates over UNION ALL with PARTIAL Output.
    execute(&mut s, "BEGIN");
    for setting in [
        "parallel_setup_cost = 0",
        "parallel_tuple_cost = 0",
        "min_parallel_table_scan_size = 0",
        "max_parallel_workers_per_gather = 4",
        "parallel_leader_participation = off",
        "enable_indexonlyscan = off",
    ] {
        execute(&mut s, &format!("SET LOCAL {setting}"));
    }
    let agg10_sql = "SELECT variance(unique1::int4), sum(unique1::int8), regr_count(unique1::float8, unique1::float8)
                     FROM (SELECT * FROM tenk1 UNION ALL SELECT * FROM tenk1
                           UNION ALL SELECT * FROM tenk1 UNION ALL SELECT * FROM tenk1) u";
    assert_eq!(
        plan_verbose(&mut s, agg10_sql),
        [
            "Finalize Aggregate",
            "Output: variance(tenk1.unique1), sum((tenk1.unique1)::bigint), regr_count((tenk1.unique1)::double precision, (tenk1.unique1)::double precision)",
            "->  Gather",
            "Output: (PARTIAL variance(tenk1.unique1)), (PARTIAL sum((tenk1.unique1)::bigint)), (PARTIAL regr_count((tenk1.unique1)::double precision, (tenk1.unique1)::double precision))",
            "Workers Planned: 4",
            "->  Partial Aggregate",
            "Output: PARTIAL variance(tenk1.unique1), PARTIAL sum((tenk1.unique1)::bigint), PARTIAL regr_count((tenk1.unique1)::double precision, (tenk1.unique1)::double precision)",
            "->  Parallel Append",
            "->  Parallel Seq Scan on public.tenk1",
            "Output: tenk1.unique1",
            "->  Parallel Seq Scan on public.tenk1 tenk1_1",
            "Output: tenk1_1.unique1",
            "->  Parallel Seq Scan on public.tenk1 tenk1_2",
            "Output: tenk1_2.unique1",
            "->  Parallel Seq Scan on public.tenk1 tenk1_3",
            "Output: tenk1_3.unique1",
        ]
    );
    let agg10_text_sql = "SELECT variance(unique1::int4)::text, sum(unique1::int8)::text, regr_count(unique1::float8, unique1::float8)::text
                          FROM (SELECT * FROM tenk1 UNION ALL SELECT * FROM tenk1
                                UNION ALL SELECT * FROM tenk1 UNION ALL SELECT * FROM tenk1) u";
    assert_eq!(
        rows(&mut s, agg10_text_sql),
        vec![vec![
            Datum::Text("8333541.588539713493".to_string()),
            Datum::Text("199980000".to_string()),
            Datum::Text("40000".to_string()),
        ]]
    );

    let agg11_sql = "SELECT variance(unique1::int8), avg(unique1::numeric)
                     FROM (SELECT * FROM tenk1 UNION ALL SELECT * FROM tenk1
                           UNION ALL SELECT * FROM tenk1 UNION ALL SELECT * FROM tenk1) u";
    assert_eq!(
        plan_verbose(&mut s, agg11_sql),
        [
            "Finalize Aggregate",
            "Output: variance((tenk1.unique1)::bigint), avg((tenk1.unique1)::numeric)",
            "->  Gather",
            "Output: (PARTIAL variance((tenk1.unique1)::bigint)), (PARTIAL avg((tenk1.unique1)::numeric))",
            "Workers Planned: 4",
            "->  Partial Aggregate",
            "Output: PARTIAL variance((tenk1.unique1)::bigint), PARTIAL avg((tenk1.unique1)::numeric)",
            "->  Parallel Append",
            "->  Parallel Seq Scan on public.tenk1",
            "Output: tenk1.unique1",
            "->  Parallel Seq Scan on public.tenk1 tenk1_1",
            "Output: tenk1_1.unique1",
            "->  Parallel Seq Scan on public.tenk1 tenk1_2",
            "Output: tenk1_2.unique1",
            "->  Parallel Seq Scan on public.tenk1 tenk1_3",
            "Output: tenk1_3.unique1",
        ]
    );
    let agg11_text_sql = "SELECT variance(unique1::int8)::text, avg(unique1::numeric)::text
                          FROM (SELECT * FROM tenk1 UNION ALL SELECT * FROM tenk1
                                UNION ALL SELECT * FROM tenk1 UNION ALL SELECT * FROM tenk1) u";
    assert_eq!(
        rows(&mut s, agg11_text_sql),
        vec![vec![
            Datum::Text("8333541.588539713493".to_string()),
            Datum::Text("4999.5000000000000000".to_string()),
        ]]
    );
    execute(&mut s, "ROLLBACK");
}

#[test]
fn with_materialized_cte_in_sublink_pulled_up_to_join() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    setup_tenk1(&mut s);

    // WITH 1 & WITH 3: materialized CTE in IN-sublink pulls up to a join instead of hashed SubPlan.
    let w1 = plan(
        &mut s,
        "WITH x AS MATERIALIZED (SELECT unique1 FROM tenk1 b)
         SELECT count(*) FROM tenk1 a WHERE unique1 IN (SELECT * FROM x)",
    );
    assert!(!w1.iter().any(|l| l.contains("SubPlan")), "{w1:?}");
    assert_eq!(
        rows(
            &mut s,
            "WITH x AS MATERIALIZED (SELECT unique1 FROM tenk1 b)
             SELECT count(*) FROM tenk1 a WHERE unique1 IN (SELECT * FROM x)",
        ),
        vec![vec![Datum::Int8(10_000)]]
    );

    // WITH 2: data-modifying materialized CTE matches PG 18.7 plan exactly.
    execute(&mut s, "BEGIN");
    assert_eq!(
        plan(
            &mut s,
            "WITH x AS MATERIALIZED (INSERT INTO tenk1 DEFAULT VALUES RETURNING unique1)
             SELECT count(*) FROM tenk1 a WHERE unique1 IN (SELECT * FROM x)",
        ),
        [
            "Aggregate",
            "CTE x",
            "->  Insert on tenk1",
            "->  Result",
            "->  Nested Loop",
            "->  HashAggregate",
            "Group Key: x.unique1",
            "->  CTE Scan on x",
            "->  Index Only Scan using tenk1_unique1 on tenk1 a",
            "Index Cond: (unique1 = x.unique1)",
        ]
    );
    execute(&mut s, "ROLLBACK");
}

#[test]
fn finalize_aggregate_does_not_leak_partial_into_sort_key() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "SET enable_partitionwise_aggregate TO true;
         SET max_parallel_workers_per_gather TO 0;
         CREATE TABLE pagg_tab (a int, b int, c text, d int) PARTITION BY LIST(c);
         CREATE TABLE pagg_tab_p1 PARTITION OF pagg_tab FOR VALUES IN ('0000', '0001', '0002', '0003', '0004');
         CREATE TABLE pagg_tab_p2 PARTITION OF pagg_tab FOR VALUES IN ('0005', '0006', '0007', '0008');
         CREATE TABLE pagg_tab_p3 PARTITION OF pagg_tab FOR VALUES IN ('0009', '0010', '0011');
         INSERT INTO pagg_tab SELECT i % 20, i % 30, to_char(i % 12, 'FM0000'), i % 30 FROM generate_series(0, 2999) i;
         ANALYZE pagg_tab;",
    );
    let out = plan(
        &mut s,
        "SELECT a, sum(b), avg(b), count(*), min(a), max(b)
         FROM pagg_tab GROUP BY a HAVING avg(d) < 15 ORDER BY 1, 2, 3",
    );
    assert!(
        out.iter().any(|l| l.contains("Finalize HashAggregate")),
        "expected Finalize HashAggregate plan, got {out:?}"
    );
    let sort_key = out.iter().find(|l| l.starts_with("Sort Key:")).expect("Sort Key line");
    assert!(
        sort_key.contains("(sum(pagg_tab.b))") && !sort_key.contains("PARTIAL"),
        "expected non-PARTIAL aggregate in Sort Key, got {sort_key:?} in {out:?}"
    );
}
