//! EXPLAIN output recorded from PostgreSQL 18.6 for plan shapes no case covers.
use crate::support;
use pgarbor::{Database, Session};
use support::*;

/// Every line of `lines` stands in the plan of `sql`, in this order.
fn assert_lines(session: &mut Session, sql: &str, lines: &[&str]) {
    let plan: Vec<String> = rows(session, sql).iter().map(|row| format!("{row:?}")).collect();
    let mut rest = plan.iter();
    for line in lines {
        assert!(rest.any(|shown| shown.contains(line)), "no {line:?} (in order) in {plan:#?}");
    }
}

#[test]
fn verbose_lists_the_keys_of_every_window() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    s.simple_query("CREATE TABLE wt (a int, b text, c int, d int)").unwrap();
    assert_lines(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF) SELECT sum(a) OVER w FROM wt WINDOW w AS (PARTITION BY b) ORDER BY c",
        &["Sort", "  Output: (sum(a) OVER w), c, b", "  ->  WindowAgg", "        Output: sum(a) OVER w, c, b"],
    );
    assert_lines(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF) SELECT d, sum(a) OVER w FROM wt WINDOW w AS (PARTITION BY b)",
        &["WindowAgg", "  Output: d, sum(a) OVER w, b"],
    );
}

#[test]
fn few_rows_are_sorted_to_group_them() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE never_analyzed (id int PRIMARY KEY, x int, y int)",
        "CREATE TABLE ga (id int, x int, y int)",
        "INSERT INTO ga SELECT g, g % 10, g % 50 FROM generate_series(1, 2000) g",
        "ANALYZE ga",
    ] {
        s.simple_query(sql).unwrap();
    }
    for (sql, node) in [
        ("SELECT x, count(*) FROM never_analyzed WHERE y = 1 GROUP BY x", "GroupAggregate"),
        ("SELECT x, y, count(*) FROM never_analyzed WHERE y > 1 GROUP BY x, y", "HashAggregate"),
        ("SELECT x, count(*) FROM ga WHERE id < 10 GROUP BY x", "GroupAggregate"),
        ("SELECT x, count(*) FROM ga WHERE y = 1 GROUP BY x", "HashAggregate"),
    ] {
        assert_lines(&mut s, &format!("EXPLAIN (COSTS OFF) {sql}"), &[node, "Seq Scan on"]);
    }
}

#[test]
fn a_sub_select_shows_the_aggregate_it_is_given() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    s.simple_query("CREATE TABLE t (id int)").unwrap();
    assert_lines(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF) SELECT (SELECT count(t.id)) FROM t",
        &["Aggregate", "  Output: (SubPlan 1)", "  SubPlan 1", "          Output: count(t.id)"],
    );
}

#[test]
fn a_hash_index_predicate_that_the_condition_implies_is_not_counted_again() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE ht (x int)",
        "INSERT INTO ht SELECT g % 100 FROM generate_series(1, 20000) g",
        "CREATE INDEX ht_x ON ht USING hash (x) WHERE x > 49",
        "ANALYZE ht",
        "SET enable_seqscan = off",
        "SET enable_indexscan = off",
    ] {
        s.simple_query(sql).unwrap();
    }
    assert_lines(&mut s, "EXPLAIN SELECT * FROM ht WHERE x = 70", &["Bitmap Heap Scan on ht", "rows=200 width=0"]);
}

#[test]
fn a_left_join_to_a_unique_key_that_nothing_reads_is_removed() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    s.simple_query("CREATE TABLE ra (id int PRIMARY KEY, b_id int)").unwrap();
    s.simple_query("CREATE TABLE rb (id int PRIMARY KEY, c_id int)").unwrap();
    let plan = rows(&mut s, "EXPLAIN (COSTS OFF) SELECT ra.* FROM ra LEFT JOIN rb ON rb.id = ra.b_id");
    assert_eq!(plan.len(), 1, "{plan:?}");
    assert_lines(&mut s, "EXPLAIN (COSTS OFF) SELECT rb.* FROM ra LEFT JOIN rb ON rb.id = ra.b_id", &["Join", "ra", "rb"]);
}

#[test]
fn an_int8_value_of_another_table_searches_an_int4_index() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE narrow_key (k int PRIMARY KEY)",
        "INSERT INTO narrow_key SELECT g FROM generate_series(1, 10000) g",
        "CREATE TABLE wide (v bigint)",
        "INSERT INTO wide VALUES (5), (5000000000), (NULL)",
        "ANALYZE",
    ] {
        s.simple_query(sql).unwrap();
    }
    let join = "SELECT k FROM wide, narrow_key WHERE k = v";
    assert_lines(&mut s, &format!("EXPLAIN (COSTS OFF) {join}"), &["Nested Loop", "Index Only Scan", "Index Cond: (k = wide.v)"]);
    assert_eq!(rows(&mut s, join).len(), 1);
}

#[test]
fn an_or_across_tables_gives_each_table_a_condition_of_its_own() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    s.simple_query("CREATE TABLE oa (x int, y int)").unwrap();
    s.simple_query("CREATE TABLE ob (x int, y int)").unwrap();
    let sql = "EXPLAIN (COSTS OFF) SELECT * FROM oa, ob WHERE (oa.x = 1 AND ob.x = 2) OR (oa.y = 3 AND ob.y = 4)";
    assert_lines(&mut s, sql, &["Filter: ((x = 1) OR (y = 3))"]);
    assert_lines(&mut s, sql, &["Filter: ((x = 2) OR (y = 4))"]);
}

#[test]
fn a_left_join_to_a_grouped_sub_query_that_nothing_reads_is_removed() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    s.simple_query("CREATE TABLE ga (id int)").unwrap();
    s.simple_query("CREATE TABLE gb (c int)").unwrap();
    let sql = "EXPLAIN (COSTS OFF) SELECT ga.* FROM ga LEFT JOIN (SELECT c FROM gb GROUP BY c) s ON ga.id = s.c";
    let plan = rows(&mut s, sql);
    assert_eq!(plan.len(), 1, "{plan:?}");
}

#[test]
fn simple_sub_queries_of_from_become_part_of_the_query() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    s.simple_query("CREATE TABLE pu (a int, b int)").unwrap();
    assert_lines(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF) SELECT x + 1 FROM (SELECT a AS x FROM pu WHERE b > 0) s",
        &["Seq Scan on public.pu", "  Output: (pu.a + 1)", "  Filter: (pu.b > 0)"],
    );
}

#[test]
fn a_condition_of_exists_on_the_outer_rows_alone_joins_them() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    s.simple_query("CREATE TABLE na (a int); CREATE TABLE nb (b int); CREATE TABLE nc (c int)").unwrap();
    assert_lines(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT * FROM na WHERE EXISTS \
         (SELECT 1 FROM nb WHERE b = a AND NOT EXISTS (SELECT 1 FROM nc WHERE c = a))",
        &["Anti Join"],
    );
}

#[test]
fn explain_names_sub_plans_as_their_results_are_used() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    s.simple_query("CREATE TABLE sa (a int); CREATE TABLE sb (b int)").unwrap();
    assert_lines(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT * FROM sa WHERE a IN (SELECT b FROM sb) OR a = (SELECT max(b) FROM sb)",
        &["Filter: ((ANY (a = (hashed SubPlan 1).col1)) OR (a = (InitPlan 2).col1))", "InitPlan 2", "SubPlan 1"],
    );
}

#[test]
fn a_rule_reaches_temporary_relations() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    s.simple_query(
        "CREATE TEMP TABLE rt (v int); CREATE TEMP VIEW rv AS SELECT v FROM rt; \
         CREATE RULE rv_ins AS ON INSERT TO rv DO INSTEAD INSERT INTO rt VALUES (new.v + 1); INSERT INTO rv VALUES (1)",
    )
    .unwrap();
    assert!(format!("{:?}", rows(&mut s, "SELECT v FROM rv")).contains('2'));
}

#[test]
fn a_window_function_over_a_built_in_one_takes_its_defaults() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    s.simple_query(
        "CREATE FUNCTION nth_def(val anyelement, n integer = 1) RETURNS anyelement \
         LANGUAGE internal WINDOW IMMUTABLE STRICT AS 'window_nth_value'",
    )
    .unwrap();
    assert!(format!("{:?}", rows(&mut s, "SELECT nth_def(n := 2, val := v) OVER () FROM (VALUES (7), (8)) t(v)")).contains('8'));
    // A sum shows the scale of the rows that are still in its frame.
    let sums = "SELECT sum(v) OVER (ORDER BY i ROWS BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING) \
                FROM (VALUES (1, 1.01), (2, 2), (3, 3)) t(i, v)";
    assert!(!format!("{:?}", rows(&mut s, sums)).contains("5.00"));
}

#[test]
fn a_with_item_inside_a_recursive_term_follows_each_step() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let sql = "WITH RECURSIVE x(a) AS ((VALUES ('a'), ('b')) UNION ALL \
               (WITH z AS (SELECT * FROM x) SELECT z.a || z1.a FROM z CROSS JOIN z AS z1 WHERE length(z.a || z1.a) < 5)) \
               SELECT count(*) FROM x";
    assert!(format!("{:?}", rows(&mut s, sql)).contains("22"));
}

#[test]
fn a_table_joined_to_itself_on_a_unique_key_is_read_once() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    s.simple_query("CREATE TABLE sj (a int UNIQUE, b int, c int UNIQUE)").unwrap();
    s.simple_query("SET enable_indexscan = off").unwrap();
    s.simple_query("SET enable_bitmapscan = off").unwrap();
    for (sql, filter) in [
        ("SELECT p.* FROM sj p, sj q WHERE q.a = p.a AND q.b = q.a - 1", "Filter: ((a IS NOT NULL) AND (b = (a - 1)))"),
        ("SELECT * FROM sj p WHERE EXISTS (SELECT FROM sj q WHERE q.a = p.a AND q.b < 10)", "Filter: ((a IS NOT NULL) AND (b < 10))"),
        ("SELECT * FROM sj j1, sj j2 WHERE j1.b = j2.b AND 1 = j1.a AND j2.a = 1", "Filter: ((b IS NOT NULL) AND (a = 1))"),
    ] {
        assert_lines(&mut s, &format!("EXPLAIN (COSTS OFF) {sql}"), &["Seq Scan on sj", filter]);
    }
    // Two different unique columns do not name the same row, and the setting keeps both reads.
    assert_lines(&mut s, "EXPLAIN (COSTS OFF) SELECT * FROM sj t1, sj t2 WHERE t1.a = t2.c", &["sj t", "sj t"]);
    s.simple_query("SET enable_self_join_elimination = off").unwrap();
    assert_lines(&mut s, "EXPLAIN (COSTS OFF) SELECT * FROM sj p, sj q WHERE q.a = p.a", &["sj ", "sj "]);
}

#[test]
fn a_from_item_of_update_and_delete_cannot_read_the_target() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    s.simple_query("CREATE TABLE xx1 (x1 int, x2 int)").unwrap();
    for sql in [
        "UPDATE xx1 SET x2 = 1 FROM (SELECT x1) ss",
        "DELETE FROM xx1 USING (SELECT xx1.x1) ss",
    ] {
        assert!(s.simple_query(sql).is_err(), "{sql}");
    }
}

#[test]
fn a_sub_query_of_using_becomes_part_of_the_delete() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    s.simple_query("CREATE TABLE p1 (a int PRIMARY KEY, b text)").unwrap();
    s.simple_query("CREATE TABLE p2 (a int PRIMARY KEY, b int)").unwrap();
    assert_lines(
        &mut s,
        "EXPLAIN (COSTS OFF) DELETE FROM p2 USING (SELECT * FROM p1 WHERE a = 1) old WHERE p2.b = old.a",
        &[
            "Delete on p2",
            "  ->  Nested Loop",
            "        ->  Index Scan using p1_pkey on p1",
            "              Index Cond: (a = 1)",
            "        ->  Seq Scan on p2",
            "              Filter: (b = 1)",
        ],
    );
}

#[test]
fn a_json_aggregate_constructor_is_computed_above_its_aggregate() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    assert_lines(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF) SELECT JSON_ARRAYAGG(i NULL ON NULL RETURNING jsonb) OVER (ORDER BY i DESC), \
         row_number() OVER (ORDER BY i) FROM generate_series(1, 3) i",
        &[
            "WindowAgg",
            "  Output: JSON_ARRAYAGG(i NULL ON NULL RETURNING jsonb) OVER w1, row_number() OVER w2, i",
            "  ->  Sort",
            "        Output: i, (jsonb_agg(i) OVER w1)",
            "        ->  WindowAgg",
            "              Output: i, jsonb_agg(i) OVER w1",
        ],
    );
}

#[test]
fn grouping_sets_over_a_few_rows_are_hashed_and_a_dummy_relation_has_no_name() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    s.simple_query("CREATE TABLE gs (a int PRIMARY KEY, e int)").unwrap();
    s.simple_query("INSERT INTO gs VALUES (1, 1), (2, 2)").unwrap();
    s.simple_query("ANALYZE gs").unwrap();
    assert_lines(&mut s, "EXPLAIN (COSTS OFF) SELECT * FROM gs GROUP BY GROUPING SETS (a, e)", &["HashAggregate"]);
    assert_lines(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF) SELECT t2.* FROM gs t1 LEFT JOIN gs t2 ON false",
        &["Nested Loop Left Join", "  Output: a, e", "  Join Filter: false"],
    );
}

#[test]
fn a_computed_grouping_key_is_returned_by_the_node_below_the_aggregate() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    assert_lines(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF) SELECT i % 2, count(*) FROM generate_series(1, 3) i GROUP BY i % 2",
        &[
            "HashAggregate",
            "  Output: ((i % 2)), count(*)",
            "  Group Key: (i.i % 2)",
            "  ->  Function Scan on pg_catalog.generate_series i",
            "        Output: (i % 2)",
        ],
    );
}
