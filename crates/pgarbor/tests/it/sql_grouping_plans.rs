//! Plans of grouping, DISTINCT and parallel queries; the expected values are PostgreSQL 18.6's.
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

#[test]
fn grouping_sets_hash_the_small_sets_that_fit_beside_a_sorted_rollup() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE g AS SELECT i AS u, i % 2 AS two, i % 4 AS four, i % 10 AS ten, i % 100 AS hundred, \
                     i % 1000 AS thousand, i % 2000 AS twothousand FROM generate_series(0, 9999) i");
    execute(&mut s, "ANALYZE g");
    execute(&mut s, "SET work_mem = '64kB'");
    execute(&mut s, "SET hash_mem_multiplier = 1.0");
    execute(&mut s, "SET max_parallel_workers_per_gather = 0");
    let got = plan(&mut s, "SELECT u, count(two), count(four), count(ten), count(hundred), count(thousand), \
                            count(twothousand), count(*) FROM g \
                            GROUP BY GROUPING SETS (u, twothousand, thousand, hundred, ten, four, two)");
    assert_eq!(got[..6], ["MixedAggregate", "Hash Key: two", "Hash Key: four", "Hash Key: ten", "Hash Key: hundred", "Group Key: u"]);
}

#[test]
fn values_in_from_are_named_with_their_range_entry() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let got = plan(&mut s, "SELECT * FROM (VALUES (1, 2), (3, 4)) v(a, b) ORDER BY a");
    assert!(got.contains(&"Sort Key: \"*VALUES*\".column1".to_string()), "{got:?}");
    let got = plan(&mut s, "VALUES (2), (1) ORDER BY 1");
    assert!(got.contains(&"Sort Key: column1".to_string()), "{got:?}");
}

#[test]
fn a_rollup_does_not_sort_by_a_key_the_conditions_make_constant() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (x int, y int)");
    execute(&mut s, "SET enable_seqscan = on");
    let got = plan(&mut s, "SELECT x, y FROM t WHERE x = 1 GROUP BY GROUPING SETS (x, y)");
    assert!(!got.windows(2).any(|w| w[0] == "->  Sort" && w[1] == "Sort Key: x"), "{got:?}");
}

#[test]
fn values_behind_a_view_are_named_with_their_range_entry() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE VIEW v(a, b) AS VALUES (1, 2), (3, 4)");
    let got = plan(&mut s, "SELECT a FROM v ORDER BY 1");
    assert!(got.contains(&"Sort Key: \"*VALUES*\".column1".to_string()), "{got:?}");
}

#[test]
fn distinct_removes_duplicates_in_the_workers_and_above_the_merge() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE d AS SELECT i % 4 AS four, i AS u FROM generate_series(1, 100000) i");
    execute(&mut s, "ANALYZE d");
    for setting in ["parallel_setup_cost=0", "parallel_tuple_cost=0", "min_parallel_table_scan_size=0"] {
        execute(&mut s, &format!("SET {setting}"));
    }
    let got = plan(&mut s, "SELECT DISTINCT four FROM d");
    assert_eq!(
        got,
        ["Unique", "->  Gather Merge", "Workers Planned: 2", "->  Sort", "Sort Key: four", "->  HashAggregate",
         "Group Key: four", "->  Parallel Seq Scan on d"]
    );
    assert_eq!(rows(&mut s, "SELECT DISTINCT four FROM d").len(), 4);
    let got = plan(&mut s, "SELECT DISTINCT u % 3 FROM d ORDER BY 1");
    assert!(got.contains(&"Sort Key: ((u % 3))".to_string()), "{got:?}");
}

#[test]
fn a_parallel_append_takes_small_members_and_reads_those_without_workers_first() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE a (x int)");
    execute(&mut s, "CREATE TABLE b () INHERITS (a)");
    execute(&mut s, "ALTER TABLE b SET (parallel_workers = 0)");
    for setting in ["parallel_setup_cost=0", "parallel_tuple_cost=0", "min_parallel_table_scan_size=0"] {
        execute(&mut s, &format!("SET {setting}"));
    }
    let got = plan(&mut s, "SELECT count(*) FROM a");
    let members: Vec<&String> = got.iter().filter(|line| line.contains("Seq Scan")).collect();
    assert_eq!(members, ["->  Seq Scan on b a_2", "->  Parallel Seq Scan on a a_1"], "{got:?}");
}

/// PostgreSQL gathers nothing for one partition, so an aggregate that workers cannot share reads them serially.
#[test]
fn an_aggregate_of_one_partition_that_cannot_be_split_has_no_gather_below() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE m (a int, c int) PARTITION BY RANGE (a);
        CREATE TABLE m1 PARTITION OF m FOR VALUES FROM (0) TO (10);
        CREATE TABLE m2 PARTITION OF m FOR VALUES FROM (10) TO (20) PARTITION BY LIST (c);
        CREATE TABLE m2a PARTITION OF m2 FOR VALUES IN (0, 2);
        CREATE TABLE m2b PARTITION OF m2 FOR VALUES IN (1, 3);
        INSERT INTO m SELECT i % 20, i % 4 FROM generate_series(0, 29999) i;
        ANALYZE m;
        SET enable_partitionwise_aggregate = on;
        SET parallel_setup_cost = 0");
    let got = plan(&mut s, "SELECT a, array_agg(DISTINCT c) FROM m GROUP BY a");
    let first_agg = got.iter().position(|line| line.contains("GroupAggregate")).expect("GroupAggregate");
    assert!(!got[first_agg..].iter().any(|line| line.contains("Gather")), "{got:?}");
    assert!(!got[first_agg..].iter().any(|line| line.contains("Parallel Append")), "{got:?}");
}
