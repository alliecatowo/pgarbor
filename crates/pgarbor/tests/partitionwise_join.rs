mod support;
use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

/// Bounds that differ but overlap one to one are still joined by pairs. The plan is PostgreSQL 18.6's.
#[test]
fn partitions_that_overlap_are_joined_by_pairs() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE l (a int, b int) PARTITION BY RANGE (a);
        CREATE TABLE l1 PARTITION OF l FOR VALUES FROM (0) TO (10);
        CREATE TABLE l2 PARTITION OF l FOR VALUES FROM (10) TO (20);
        CREATE TABLE r (a int, b int) PARTITION BY RANGE (a);
        CREATE TABLE r1 PARTITION OF r FOR VALUES FROM (0) TO (5);
        CREATE TABLE r2 PARTITION OF r FOR VALUES FROM (10) TO (30);
        INSERT INTO l SELECT g, g*2 FROM generate_series(0,19) g;
        INSERT INTO r SELECT g, g*3 FROM generate_series(0,4) g;
        INSERT INTO r SELECT g, g*3 FROM generate_series(10,19) g;
        ANALYZE;
        SET enable_partitionwise_join = on;
        SET enable_mergejoin = off;
        SET enable_nestloop = off");
    let query = "SELECT l.a, r.b FROM l JOIN r ON l.a = r.a WHERE l.a IN (3, 12)";
    let plan: Vec<Datum> = rows(&mut s, &format!("EXPLAIN (COSTS OFF) {query}")).into_iter().flatten().collect();
    let want = [
        "Append",
        "  ->  Hash Join",
        "        Hash Cond: (r_1.a = l_1.a)",
        "        ->  Seq Scan on r1 r_1",
        "        ->  Hash",
        "              ->  Seq Scan on l1 l_1",
        "                    Filter: (a = ANY ('{3,12}'::integer[]))",
        "  ->  Hash Join",
        "        Hash Cond: (r_2.a = l_2.a)",
        "        ->  Seq Scan on r2 r_2",
        "        ->  Hash",
        "              ->  Seq Scan on l2 l_2",
        "                    Filter: (a = ANY ('{3,12}'::integer[]))",
    ];
    assert_eq!(plan, want.map(Datum::text));
    let found = rows(&mut s, &format!("{query} ORDER BY 1"));
    assert_eq!(found, vec![vec![Datum::Int4(3), Datum::Int4(9)], vec![Datum::Int4(12), Datum::Int4(36)]]);
}

/// Sorted groups of interleaved list partitions are merged, not appended. The plan is PostgreSQL 18.6's.
#[test]
fn sorted_groups_of_partitions_are_merged() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE g (a int, b int) PARTITION BY LIST (a);
        CREATE TABLE g1 PARTITION OF g FOR VALUES IN (1, 3);
        CREATE TABLE g2 PARTITION OF g FOR VALUES IN (2, 4);
        INSERT INTO g SELECT i % 4 + 1, i % 3 FROM generate_series(0, 999) i;
        ANALYZE g;
        SET enable_partitionwise_aggregate = on;
        SET max_parallel_workers_per_gather = 0;
        SET enable_hashagg = off");
    let query = "SELECT a, count(*) FROM g GROUP BY a ORDER BY a";
    let plan: Vec<Datum> = rows(&mut s, &format!("EXPLAIN (COSTS OFF) {query}")).into_iter().flatten().collect();
    let want = [
        "Merge Append",
        "  Sort Key: g.a",
        "  ->  GroupAggregate",
        "        Group Key: g.a",
        "        ->  Sort",
        "              Sort Key: g.a",
        "              ->  Seq Scan on g1 g",
        "  ->  GroupAggregate",
        "        Group Key: g_1.a",
        "        ->  Sort",
        "              Sort Key: g_1.a",
        "              ->  Seq Scan on g2 g_1",
    ];
    assert_eq!(plan, want.map(Datum::text));
    let count = |a| vec![Datum::Int4(a), Datum::Int8(250)];
    assert_eq!(rows(&mut s, query), (1..=4).map(count).collect::<Vec<_>>());
    // The states of the parts are combined where a group has rows in both.
    execute(&mut s, "RESET enable_hashagg");
    let found = rows(&mut s, "SELECT b, count(*), sum(a) FROM g GROUP BY b ORDER BY b");
    let group = |b, n, sum| vec![Datum::Int4(b), Datum::Int8(n), Datum::Int8(sum)];
    assert_eq!(found, vec![group(0, 334, 835), group(1, 333, 832), group(2, 333, 833)]);
}
