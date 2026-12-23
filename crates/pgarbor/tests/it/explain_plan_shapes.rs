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
