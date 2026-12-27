//! Integration tests for Wave 12 lane 12E: EXPLAIN, pushdown, and DML output parity.

use crate::support::{execute, rows, session};
use pgarbor::{Database, OpenOptions};
use pgarbor_types::Datum;

fn explain_text(s: &mut pgarbor::Session, sql: &str) -> String {
    rows(s, sql)
        .into_iter()
        .flatten()
        .map(|d| match d {
            Datum::Text(t) => t,
            other => panic!("expected text line in EXPLAIN output, got {other:?}"),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn wave12_12e_with_inherit_join_partition_prune_explain_parity() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("wave12_12e.pga");
    let db = Database::create(&path, OpenOptions::default()).expect("create db");
    let mut s = session(&db, "main");
    for stmt in [
        "CREATE TABLE int8_tbl(q1 int8, q2 int8)",
        "CREATE TABLE int4_tbl(f1 int)",
        "CREATE TABLE parted_tab (a int, b char) PARTITION BY LIST (a)",
        "CREATE TABLE parted_tab_part1 PARTITION OF parted_tab FOR VALUES IN (1)",
        "CREATE TABLE matest0 (id int PRIMARY KEY, name text)",
        "CREATE TABLE matest1 (id int PRIMARY KEY) INHERITS (matest0)",
        "CREATE TABLE matest2 (id int PRIMARY KEY) INHERITS (matest0)",
        "CREATE TABLE matest3 (id int PRIMARY KEY) INHERITS (matest0)",
        "CREATE INDEX matest0i ON matest0 ((1 - id))",
        "CREATE INDEX matest1i ON matest1 ((1 - id))",
        "CREATE INDEX matest3i ON matest3 ((1 - id))",
        "CREATE TABLE inhpar (f1 int, f2 text) PARTITION BY RANGE (f1)",
        "CREATE TABLE inhcld1 PARTITION OF inhpar FOR VALUES FROM (1) TO (5)",
        "CREATE TABLE inhcld2 PARTITION OF inhpar FOR VALUES FROM (5) TO (100)",
        "CREATE TABLE part_abc (a int, b text, c bool) PARTITION BY LIST (a)",
        "CREATE TABLE part_abc_1 (b text, a int, c bool)",
        "CREATE TABLE part_abc_2 (a int, c bool, b text)",
        "ALTER TABLE part_abc ATTACH PARTITION part_abc_1 FOR VALUES IN (1)",
        "ALTER TABLE part_abc ATTACH PARTITION part_abc_2 FOR VALUES IN (2)",
        "CREATE VIEW part_abc_view AS SELECT * FROM part_abc WHERE b <> 'a' WITH CHECK OPTION",
    ] {
        execute(&mut s, stmt);
    }
    drop(s);
    db.close().unwrap();
    drop(db);

    let db = Database::open(&path, OpenOptions::default()).expect("reopen db");
    let mut s = session(&db, "main");

    // with:2950
    let with_plan = explain_text(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF) SELECT q1 FROM (WITH t_cte AS MATERIALIZED (SELECT * FROM int8_tbl t) SELECT q1, (SELECT q2 FROM t_cte WHERE t_cte.q1 = i8.q1) AS t_sub FROM int8_tbl i8) ss",
    );
    assert_eq!(
        with_plan,
        [
            "Subquery Scan on ss",
            "  Output: ss.q1",
            "  ->  Seq Scan on public.int8_tbl i8",
            "        Output: i8.q1, NULL::bigint",
            "        CTE t_cte",
            "          ->  Seq Scan on public.int8_tbl t",
            "                Output: t.q1, t.q2",
        ]
        .join("\n"),
        "with:2950:\n{with_plan}"
    );

    // inherit:698
    let dummy_upd = explain_text(&mut s, "EXPLAIN UPDATE parted_tab SET a = 2 WHERE false");
    assert!(dummy_upd.contains("->  Result  (cost=0.00..0.00 rows=0 width=10)"), "inherit:698:\n{dummy_upd}");

    // inherit:1752
    execute(&mut s, "SET enable_seqscan = off");
    let minmax = explain_text(&mut s, "EXPLAIN (VERBOSE, COSTS OFF) SELECT min(1 - id) FROM matest0");
    assert!(minmax.contains("Result\n  Output: (InitPlan 1).col1"), "inherit:1752 root:\n{minmax}");
    assert!(minmax.contains("->  Result\n                Output: ((1 - matest0.id))"), "inherit:1752 inner:\n{minmax}");
    execute(&mut s, "SET enable_seqscan = on");

    // inherit:2088
    let inh_upd = explain_text(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF) UPDATE inhpar i SET (f1, f2) = (SELECT i.f1, i.f2 || '-' FROM int4_tbl LIMIT 1)",
    );
    assert!(
        inh_upd.contains("Output: (SubPlan 1).col1, (SubPlan 1).col2, (rescan SubPlan 1), i_1.tableoid, i_1.ctid\n"),
        "inherit:2088 child 1:\n{inh_upd}"
    );
    assert!(
        inh_upd.contains("Output: (SubPlan 1).col1, (SubPlan 1).col2, (rescan SubPlan 1), i_2.tableoid, i_2.ctid"),
        "inherit:2088 child 2:\n{inh_upd}"
    );
    assert!(inh_upd.contains("Output: (i_1.f1), ((i_1.f2 || '-'::text))"), "inherit:2088 SubPlan 1:\n{inh_upd}");

    // join:2561
    let join_plan = explain_text(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT * FROM int4_tbl t1 LEFT JOIN (int4_tbl t2 LEFT JOIN int4_tbl t3 ON t2.f1 > 0) ON t2.f1 > 1 LEFT JOIN int4_tbl t4 ON t2.f1 > 2 AND t3.f1 > 3 WHERE t1.f1 = COALESCE(t2.f1, 1)",
    );
    let p_t1 = join_plan.find("Seq Scan on int4_tbl t1").expect("t1");
    let p_t2 = join_plan.find("Seq Scan on int4_tbl t2").expect("t2");
    let p_t3 = join_plan.find("Seq Scan on int4_tbl t3").expect("t3");
    let p_t4 = join_plan.find("Seq Scan on int4_tbl t4").expect("t4");
    assert!(p_t1 < p_t2 && p_t2 < p_t3 && p_t3 < p_t4, "join:2561:\n{join_plan}");
    assert!(join_plan.contains("Join Filter: (t2.f1 > 0)"), "join:2561:\n{join_plan}");
    assert!(join_plan.contains("Filter: (f1 > 1)"), "join:2561:\n{join_plan}");

    // partition_prune:4746,4765 (parameter $2 kept in partition scan Output:)
    execute(&mut s, "SET plan_cache_mode = force_generic_plan");
    execute(&mut s, "PREPARE update_part_abc_view AS UPDATE part_abc_view SET b = $2 WHERE a = $1 RETURNING *");
    let upd_plan = explain_text(&mut s, "EXPLAIN (VERBOSE, COSTS OFF) EXECUTE update_part_abc_view (1, 'd')");
    assert!(upd_plan.contains("Output: $2, part_abc_1.tableoid, part_abc_1.ctid"), "partition_prune:4746:\n{upd_plan}");
    let upd_plan2 = explain_text(&mut s, "EXPLAIN (VERBOSE, COSTS OFF) EXECUTE update_part_abc_view (2, 'a')");
    assert!(upd_plan2.contains("Output: $2, "), "partition_prune:4765:\n{upd_plan2}");

    drop(s);
    db.close().unwrap();
}
