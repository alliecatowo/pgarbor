//! Partitions left out of a scan: by a stable function of a parameter when EXPLAIN shows a generic plan, and by equality
//! under a deterministic collation for a table of an older build (its rows sit in byte order). The plan text for the
//! first is PostgreSQL 18.6's; the rows are PostgreSQL's for the second.
use super::partition_old_order::forget_the_mark;
use crate::support::{execute, rows, session};
use pgarbor::{Database, OpenOptions, Session};
use pgarbor_types::Datum;

fn lines(s: &mut Session, sql: &str) -> Vec<String> {
    rows(s, sql)
        .into_iter()
        .map(|row| match row.as_slice() {
            [Datum::Text(t)] => t.clone(),
            other => panic!("{sql}: {other:?}"),
        })
        .collect()
}

#[test]
fn a_stable_function_of_a_parameter_prunes_the_explained_generic_plan() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE probe_p23_scans_t (k int, v text) PARTITION BY RANGE (k)",
        "CREATE TABLE probe_p23_scans_t1 PARTITION OF probe_p23_scans_t FOR VALUES FROM (0) TO (10)",
        "CREATE TABLE probe_p23_scans_t2 PARTITION OF probe_p23_scans_t FOR VALUES FROM (10) TO (20)",
        "CREATE FUNCTION probe_p23_scans_f(int) RETURNS int LANGUAGE plpgsql STABLE AS $$ BEGIN RETURN $1; END $$",
        "PREPARE probe_p23_scans_q(int) AS SELECT * FROM probe_p23_scans_t WHERE k = probe_p23_scans_f($1)",
    ] {
        execute(&mut s, sql);
    }
    // PostgreSQL 18.6 output for `EXPLAIN (COSTS OFF) EXECUTE probe_p23_scans_q(5)` as a custom plan.
    assert_eq!(
        lines(&mut s, "EXPLAIN (COSTS OFF) EXECUTE probe_p23_scans_q(5)"),
        [
            "Append",
            "  Subplans Removed: 1",
            "  ->  Seq Scan on probe_p23_scans_t1 probe_p23_scans_t_1",
            "        Filter: (k = probe_p23_scans_f(5))",
        ]
    );
    // The generic plan, which the test is named for: the stable call is evaluated when the plan starts.
    execute(&mut s, "SET plan_cache_mode = force_generic_plan");
    // PostgreSQL 18.6 output for the same EXPLAIN as a generic plan.
    assert_eq!(
        lines(&mut s, "EXPLAIN (COSTS OFF) EXECUTE probe_p23_scans_q(5)"),
        [
            "Append",
            "  Subplans Removed: 1",
            "  ->  Seq Scan on probe_p23_scans_t1 probe_p23_scans_t_1",
            "        Filter: (k = probe_p23_scans_f($1))",
        ]
    );
}

#[test]
fn an_unknown_stable_value_keeps_the_known_key_pruning_of_a_generic_plan() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE probe_p23_scans_h (k int, j int) PARTITION BY RANGE (k, j)",
        "CREATE TABLE probe_p23_scans_h1 PARTITION OF probe_p23_scans_h FOR VALUES FROM (0, 0) TO (10, 10)",
        "CREATE TABLE probe_p23_scans_h2 PARTITION OF probe_p23_scans_h FOR VALUES FROM (10, 10) TO (20, 20)",
        "CREATE FUNCTION probe_p23_scans_g(int) RETURNS int LANGUAGE plpgsql STABLE AS $$ BEGIN RETURN $1; END $$",
        "SET plan_cache_mode = force_generic_plan",
        "PREPARE probe_p23_scans_hp(int, int) AS SELECT * FROM probe_p23_scans_h WHERE k = $1 AND j = probe_p23_scans_g($2)",
    ] {
        execute(&mut s, sql);
    }
    // PostgreSQL 18.6 output for `EXPLAIN (COSTS OFF) EXECUTE probe_p23_scans_hp(10, 5)`: the key `k` alone cannot
    // choose a partition here, so the stable value of `j` does, and the parameter of the other key does not hide it.
    assert_eq!(
        lines(&mut s, "EXPLAIN (COSTS OFF) EXECUTE probe_p23_scans_hp(10, 5)"),
        [
            "Append",
            "  Subplans Removed: 1",
            "  ->  Seq Scan on probe_p23_scans_h1 probe_p23_scans_h_1",
            "        Filter: ((k = $1) AND (j = probe_p23_scans_g($2)))",
        ]
    );
}

#[test]
fn equality_under_a_deterministic_collation_prunes_an_older_table() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("old_scan.pga");
    {
        let db = Database::create(&path, OpenOptions::default()).unwrap();
        let mut s = session(&db, "main");
        for sql in [
            "CREATE TABLE t (a text COLLATE \"en-x-icu\") PARTITION BY RANGE (a)",
            "CREATE TABLE p PARTITION OF t FOR VALUES FROM ('a') TO ('z')",
            "CREATE TABLE d PARTITION OF t DEFAULT",
        ] {
            execute(&mut s, sql);
        }
        assert_eq!(forget_the_mark(&db), 1);
    }
    let db = Database::open(&path, OpenOptions::default()).unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "INSERT INTO t VALUES ('a'), ('E')");
    // Byte order puts 'E' in the default partition, and equal bytes are equal under any deterministic collation.
    assert_eq!(lines(&mut s, "SELECT a FROM t WHERE a = 'E' COLLATE \"en_US\" ORDER BY a"), ["E"]);
    let plan = lines(&mut s, "EXPLAIN (COSTS OFF) SELECT a FROM t WHERE a = 'E' COLLATE \"en_US\"");
    assert!(plan.iter().any(|l| l.contains("on d")), "{plan:?}");
    assert!(!plan.iter().any(|l| l.contains("on p")), "{plan:?}");
    // An ordering comparison under the ICU collation still says nothing about where the rows are.
    let plan = lines(&mut s, "EXPLAIN (COSTS OFF) SELECT a FROM t WHERE a < 'b'");
    assert!(plan.iter().any(|l| l.contains("on p")), "{plan:?}");
}

#[test]
fn a_retained_from_subquery_is_shown_as_a_subquery_scan() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE probe_p23_scans_b (a int, b int)");
    // PostgreSQL 18.6 output for `EXPLAIN (COSTS OFF)` of a LIMIT subquery with an outer filter.
    assert_eq!(
        lines(&mut s, "EXPLAIN (COSTS OFF) SELECT * FROM (SELECT a, b FROM probe_p23_scans_b LIMIT 10) s WHERE s.b = 3"),
        [
            "Subquery Scan on s",
            "  Filter: (s.b = 3)",
            "  ->  Limit",
            "        ->  Seq Scan on probe_p23_scans_b",
        ]
    );
}
