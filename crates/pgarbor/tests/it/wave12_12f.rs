//! Wave 12 lane 12F regression tests covering `partition_aggregate`, `join`,
//! `partition_join`, and `partition_prune` planner parity fixes.

use crate::support;

use pgarbor::{Database, OpenOptions, Session};
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn plan_lines(s: &mut Session, sql: &str) -> Vec<String> {
    rows(s, &format!("EXPLAIN (COSTS OFF) {sql}"))
        .into_iter()
        .map(|row| match row.first() {
            Some(Datum::Text(line)) => line.trim().to_string(),
            other => format!("{other:?}"),
        })
        .collect()
}

#[test]
fn partition_aggregate_keeps_partial_hashagg_above_parallel_append_for_nonparallel_full_parts() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("pagg_para.pga");
    let db = Database::create(&path, OpenOptions::default()).expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "SET enable_partitionwise_aggregate TO true");
    execute(&mut s, "SET enable_incremental_sort TO off");
    execute(&mut s, "SET min_parallel_table_scan_size TO '8kB'");
    execute(&mut s, "SET parallel_setup_cost TO 10");
    execute(&mut s, "CREATE TABLE pagg_tab_para(x int, y int) PARTITION BY RANGE(x)");
    execute(&mut s, "CREATE TABLE pagg_tab_para_p1 PARTITION OF pagg_tab_para FOR VALUES FROM (0) TO (12)");
    execute(&mut s, "CREATE TABLE pagg_tab_para_p2 PARTITION OF pagg_tab_para FOR VALUES FROM (12) TO (22)");
    execute(&mut s, "CREATE TABLE pagg_tab_para_p3 PARTITION OF pagg_tab_para FOR VALUES FROM (22) TO (30)");
    execute(&mut s, "INSERT INTO pagg_tab_para SELECT i % 30, i % 20 FROM generate_series(0, 29999) i");

    // All partitions parallel: Partial HashAggregate stays pushed below Parallel Append.
    execute(&mut s, "ANALYZE pagg_tab_para");
    let all_par = plan_lines(
        &mut s,
        "SELECT x, sum(y), avg(y), count(*) FROM pagg_tab_para GROUP BY x HAVING avg(y) < 7 ORDER BY 1, 2, 3",
    );
    let pa_idx = all_par.iter().position(|l| l == "->  Parallel Append").expect("Parallel Append");
    assert!(
        all_par[pa_idx + 1].starts_with("->  Partial HashAggregate"),
        "expected pushed Partial HashAggregate when all partitions are parallel: {all_par:?}"
    );

    // Two partitions non-parallel (`pagg_tab_para_p1`, `pagg_tab_para_p3`): `Partial HashAggregate`
    // stays above `Parallel Append` matching PG 18.7 `partition_aggregate:1463`.
    execute(&mut s, "ALTER TABLE pagg_tab_para_p1 SET (parallel_workers = 0)");
    execute(&mut s, "ALTER TABLE pagg_tab_para_p3 SET (parallel_workers = 0)");
    execute(&mut s, "ANALYZE pagg_tab_para");
    let two_np = plan_lines(
        &mut s,
        "SELECT x, sum(y), avg(y), sum(x+y), count(*) FROM pagg_tab_para GROUP BY x HAVING avg(y) < 7 ORDER BY 1, 2, 3",
    );
    let ph_idx = two_np.iter().position(|l| l == "->  Partial HashAggregate").expect("Partial HashAggregate");
    assert!(
        two_np.iter().skip(ph_idx + 1).any(|l| l == "->  Parallel Append"),
        "expected Parallel Append below Partial HashAggregate: {two_np:?}"
    );
    assert_eq!(two_np.iter().filter(|l| l.contains("Partial HashAggregate")).count(), 1);
    let res = rows(
        &mut s,
        "SELECT x, sum(y), avg(y), sum(x+y), count(*) FROM pagg_tab_para GROUP BY x HAVING avg(y) < 7 ORDER BY 1, 2, 3",
    );
    assert_eq!(res.len(), 6);

    // All three partitions non-parallel: `Partial HashAggregate` stays above `Parallel Append`
    // matching PG 18.7 `partition_aggregate:1497`.
    execute(&mut s, "ALTER TABLE pagg_tab_para_p2 SET (parallel_workers = 0)");
    execute(&mut s, "ANALYZE pagg_tab_para");
    let all_np = plan_lines(
        &mut s,
        "SELECT x, sum(y), avg(y), sum(x+y), count(*) FROM pagg_tab_para GROUP BY x HAVING avg(y) < 7 ORDER BY 1, 2, 3",
    );
    assert_eq!(all_np.iter().filter(|l| l.contains("Partial HashAggregate")).count(), 1);
    assert!(all_np.iter().any(|l| l == "->  Parallel Append"));

    drop(s);
    db.close().unwrap();
    drop(db);
}

#[test]
fn join_empty_group_by_folds_to_bare_result() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TEMP TABLE parted_b (id int PRIMARY KEY) PARTITION BY RANGE(id)");
    execute(&mut s, "CREATE TEMP TABLE parted_b1 PARTITION OF parted_b FOR VALUES FROM (0) TO (10)");

    for q in [
        "SELECT 1 FROM (SELECT t1.id FROM parted_b t1 LEFT JOIN parted_b t2 ON t1.id = t2.id) s WHERE s.id = 1 GROUP BY ()",
        "SELECT 1 FROM parted_b t1 JOIN (SELECT t2.id FROM parted_b t2 LEFT JOIN parted_b t3 ON t2.id = t3.id) s ON t1.id = s.id GROUP BY ()",
        "SELECT 1 FROM parted_b t1 JOIN (SELECT t2.id FROM parted_b t2 LEFT JOIN parted_b t3 ON t2.id = t3.id) s ON (t1.id = 1 AND s.id = 2) OR (t1.id = 3 AND s.id = 4) GROUP BY ()",
    ] {
        assert_eq!(plan_lines(&mut s, q), vec!["Result"], "query: {q}");
        assert_eq!(rows(&mut s, q), vec![vec![Datum::Int4(1)]]);
    }

    assert_eq!(rows(&mut s, "SELECT 1 FROM parted_b GROUP BY (), ()"), vec![vec![Datum::Int4(1)]]);
    assert_eq!(
        rows(&mut s, "SELECT 1 FROM parted_b GROUP BY GROUPING SETS ((), ())"),
        vec![vec![Datum::Int4(1)], vec![Datum::Int4(1)]]
    );
    assert!(rows(&mut s, "SELECT 1 FROM parted_b GROUP BY () HAVING false").is_empty());
}

#[test]
fn partition_join_prefers_sort_over_hashagg_when_keys_are_equal() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "SET enable_partitionwise_join TO true");
    execute(&mut s, "SET enable_partitionwise_aggregate TO false");
    execute(&mut s, "CREATE TABLE plt1 (a int, b int, c text) PARTITION BY LIST(c)");
    execute(&mut s, "CREATE TABLE plt1_p1 PARTITION OF plt1 FOR VALUES IN ('0000', '0003', '0004', '0010')");
    execute(&mut s, "CREATE TABLE plt1_p2 PARTITION OF plt1 FOR VALUES IN ('0001', '0005', '0002', '0009')");
    execute(&mut s, "CREATE TABLE plt1_p3 PARTITION OF plt1 FOR VALUES IN ('0006', '0007', '0008', '0011')");
    execute(&mut s, "INSERT INTO plt1 SELECT i, i, to_char(i/50, 'FM0000') FROM generate_series(0, 599, 2) i");
    execute(&mut s, "ALTER TABLE plt1 DETACH PARTITION plt1_p3");
    execute(&mut s, "ALTER TABLE plt1 ATTACH PARTITION plt1_p3 DEFAULT");
    execute(&mut s, "ANALYZE plt1");
    execute(&mut s, "CREATE TABLE plt2 (a int, b int, c text) PARTITION BY LIST(c)");
    execute(&mut s, "CREATE TABLE plt2_p1 PARTITION OF plt2 FOR VALUES IN ('0000', '0003', '0004', '0010')");
    execute(&mut s, "CREATE TABLE plt2_p2 PARTITION OF plt2 FOR VALUES IN ('0001', '0005', '0002', '0009')");
    execute(&mut s, "CREATE TABLE plt2_p3 PARTITION OF plt2 FOR VALUES IN ('0006', '0007', '0008', '0011')");
    execute(&mut s, "INSERT INTO plt2 SELECT i, i, to_char(i/50, 'FM0000') FROM generate_series(0, 599, 3) i");
    execute(&mut s, "ALTER TABLE plt2 DETACH PARTITION plt2_p3");
    execute(&mut s, "ALTER TABLE plt2 ATTACH PARTITION plt2_p3 DEFAULT");
    execute(&mut s, "ANALYZE plt2");

    let lines = plan_lines(
        &mut s,
        "SELECT avg(t1.a), avg(t2.b), t1.c, t2.c FROM plt1 t1 RIGHT JOIN plt2 t2 ON t1.c = t2.c WHERE t1.a % 25 = 0 GROUP BY t1.c, t2.c ORDER BY t1.c, t2.c",
    );
    assert_eq!(lines[0], "Sort", "expected Sort top node: {lines:?}");
    assert_eq!(lines[2], "->  HashAggregate", "expected HashAggregate below Sort: {lines:?}");
}

#[test]
fn partition_prune_keeps_nested_parallel_append_initplans_local() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("prune_pa.pga");
    let db = Database::create(&path, OpenOptions::default()).expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "SET parallel_setup_cost TO 0");
    execute(&mut s, "SET parallel_tuple_cost TO 0");
    execute(&mut s, "CREATE TABLE listp (a int) PARTITION BY LIST(a)");
    execute(&mut s, "CREATE TABLE listp_12 PARTITION OF listp FOR VALUES IN (1, 2) PARTITION BY LIST(a)");
    execute(&mut s, "CREATE TABLE listp_12_1 PARTITION OF listp_12 FOR VALUES IN (1)");
    execute(&mut s, "CREATE TABLE listp_12_2 PARTITION OF listp_12 FOR VALUES IN (2)");
    execute(&mut s, "ALTER TABLE listp_12_1 SET (parallel_workers = 0)");

    let lines = plan_lines(
        &mut s,
        "SELECT * FROM listp WHERE a = (SELECT 1) UNION ALL SELECT * FROM listp WHERE a = (SELECT 2)",
    );
    let gather_idx = lines.iter().position(|l| l == "Gather").expect("Gather");
    let outer_pa_idx = lines.iter().position(|l| l == "->  Parallel Append").expect("outer Parallel Append");
    assert!(
        !lines[gather_idx..outer_pa_idx].iter().any(|l| l.starts_with("InitPlan ")),
        "InitPlans must not hoist onto Gather: {lines:?}"
    );
    assert_eq!(lines.iter().filter(|l| l.starts_with("InitPlan ")).count(), 2, "{lines:?}");

    let single = plan_lines(&mut s, "SELECT * FROM listp WHERE a = (SELECT 1)");
    let s_pa = single.iter().position(|l| l == "->  Parallel Append").expect("Parallel Append");
    assert!(
        single[..s_pa].iter().any(|l| l.starts_with("InitPlan ")),
        "single-branch InitPlan stays on Gather: {single:?}"
    );

    drop(s);
    db.close().unwrap();
    drop(db);
}
