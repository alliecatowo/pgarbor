use crate::support;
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

/// Partitions with other values, a default partition among them, are matched where each has one partner. The plan is
/// PostgreSQL 18.6's.
#[test]
fn partitions_with_other_bounds_are_matched() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE ml (a int) PARTITION BY LIST (a);
        CREATE TABLE ml1 PARTITION OF ml FOR VALUES IN (NULL, 1, 3);
        CREATE TABLE ml2 PARTITION OF ml FOR VALUES IN (4, 6);
        CREATE TABLE mr (a int) PARTITION BY LIST (a);
        CREATE TABLE mr1 PARTITION OF mr FOR VALUES IN (3, 1);
        CREATE TABLE mr2 PARTITION OF mr DEFAULT;
        CREATE TABLE mr3 PARTITION OF mr FOR VALUES IN (NULL, 7);
        CREATE TABLE mr4 PARTITION OF mr FOR VALUES IN (4, 6);
        INSERT INTO ml SELECT (ARRAY[1,3,4,6,NULL])[i % 5 + 1] FROM generate_series(0, 99) i;
        INSERT INTO mr SELECT (ARRAY[1,3,6,7,NULL])[i % 5 + 1] FROM generate_series(0, 49) i;
        ANALYZE ml; ANALYZE mr;
        SET enable_partitionwise_join = on;
        SET enable_mergejoin = off;
        SET enable_nestloop = off");
    let query = "SELECT count(*) FROM ml l JOIN mr r ON l.a = r.a";
    let plan: Vec<Datum> = rows(&mut s, &format!("EXPLAIN (COSTS OFF) {query}")).into_iter().flatten().collect();
    let want = [
        "Aggregate",
        "  ->  Append",
        "        ->  Hash Join",
        "              Hash Cond: (l_1.a = r_1.a)",
        "              ->  Seq Scan on ml1 l_1",
        "              ->  Hash",
        "                    ->  Seq Scan on mr1 r_1",
        "        ->  Hash Join",
        "              Hash Cond: (l_2.a = r_2.a)",
        "              ->  Seq Scan on ml2 l_2",
        "              ->  Hash",
        "                    ->  Seq Scan on mr4 r_2",
    ];
    assert_eq!(plan, want.map(Datum::text));
    assert_eq!(rows(&mut s, query), vec![vec![Datum::Int8(600)]]);
}

/// The input of each partition is sorted for the aggregate's own order too, while the partitions' groups are merged
/// by the grouping key alone. The plan is PostgreSQL 18.6's.
#[test]
fn sorted_groups_with_ordered_aggregates_are_merged_by_the_group_key() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE g (a int, b int) PARTITION BY LIST (a);
        CREATE TABLE g1 PARTITION OF g FOR VALUES IN (1, 3);
        CREATE TABLE g2 PARTITION OF g FOR VALUES IN (2, 4);
        INSERT INTO g SELECT i % 4 + 1, i % 3 FROM generate_series(0, 999) i;
        ANALYZE g;
        SET enable_partitionwise_aggregate = on;
        SET max_parallel_workers_per_gather = 0");
    let query = "SELECT a, string_agg(b::text, '' ORDER BY b DESC) FROM g GROUP BY a ORDER BY a";
    let plan: Vec<Datum> = rows(&mut s, &format!("EXPLAIN (COSTS OFF) {query}")).into_iter().flatten().collect();
    let want = [
        "Merge Append",
        "  Sort Key: g.a",
        "  ->  GroupAggregate",
        "        Group Key: g.a",
        "        ->  Sort",
        "              Sort Key: g.a, g.b DESC",
        "              ->  Seq Scan on g1 g",
        "  ->  GroupAggregate",
        "        Group Key: g_1.a",
        "        ->  Sort",
        "              Sort Key: g_1.a, g_1.b DESC",
        "              ->  Seq Scan on g2 g_1",
    ];
    assert_eq!(plan, want.map(Datum::text));
    let found = rows(&mut s, query);
    let keys: Vec<&Datum> = found.iter().map(|row| &row[0]).collect();
    assert_eq!(keys, [&Datum::Int4(1), &Datum::Int4(2), &Datum::Int4(3), &Datum::Int4(4)]);
}

/// The first rows of a partitionwise join in an order come from the joins of the partitions, merged. The plan is
/// PostgreSQL 18.6's.
#[test]
fn ordered_joins_of_partitions_are_merged() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE f (id bigint, PRIMARY KEY (id)) PARTITION BY RANGE (id);
        CREATE TABLE f0 PARTITION OF f FOR VALUES FROM ('0') TO ('1000');
        CREATE TABLE f1 PARTITION OF f FOR VALUES FROM ('1000') TO ('2000');
        INSERT INTO f (id) (SELECT generate_series(0, 1999));
        ANALYZE f;
        SET enable_partitionwise_join = on;
        SET max_parallel_workers_per_gather = 0");
    let query = "SELECT x.id, y.id FROM f x LEFT JOIN f y USING (id) ORDER BY x.id LIMIT 3";
    let plan: Vec<Datum> = rows(&mut s, &format!("EXPLAIN (COSTS OFF) {query}")).into_iter().flatten().collect();
    let want = [
        "Limit",
        "  ->  Merge Append",
        "        Sort Key: x.id",
        "        ->  Merge Left Join",
        "              Merge Cond: (x_1.id = y_1.id)",
        "              ->  Index Only Scan using f0_pkey on f0 x_1",
        "              ->  Index Only Scan using f0_pkey on f0 y_1",
        "        ->  Merge Left Join",
        "              Merge Cond: (x_2.id = y_2.id)",
        "              ->  Index Only Scan using f1_pkey on f1 x_2",
        "              ->  Index Only Scan using f1_pkey on f1 y_2",
    ];
    assert_eq!(plan, want.map(Datum::text));
    let found = rows(&mut s, query);
    assert_eq!(found, [0, 1, 2].map(|n| vec![Datum::Int8(n), Datum::Int8(n)]).to_vec());
}

/// The column that `FULL JOIN ... USING` makes stays a partition key in the next join. The plan and the rows are
/// PostgreSQL 18.6's.
#[test]
fn full_joins_using_the_key_are_joined_by_pairs() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE a (k int, v int) PARTITION BY RANGE (k);
        CREATE TABLE a1 PARTITION OF a FOR VALUES FROM (0) TO (10);
        CREATE TABLE a2 PARTITION OF a FOR VALUES FROM (10) TO (20);
        INSERT INTO a SELECT g, g FROM generate_series(0,19,2) g;
        CREATE TABLE b (k int, v int) PARTITION BY RANGE (k);
        CREATE TABLE b1 PARTITION OF b FOR VALUES FROM (0) TO (10);
        CREATE TABLE b2 PARTITION OF b FOR VALUES FROM (10) TO (20);
        INSERT INTO b SELECT g, g FROM generate_series(0,19,3) g;
        CREATE TABLE c (k int, v int) PARTITION BY RANGE (k);
        CREATE TABLE c1 PARTITION OF c FOR VALUES FROM (0) TO (10);
        CREATE TABLE c2 PARTITION OF c FOR VALUES FROM (10) TO (20);
        INSERT INTO c SELECT g, g FROM generate_series(0,19,5) g;
        ANALYZE;
        SET enable_partitionwise_join = on;
        SET max_parallel_workers_per_gather = 0");
    let from = "FROM a FULL JOIN b USING (k) FULL JOIN c USING (k)";
    let plan: Vec<Datum> =
        rows(&mut s, &format!("EXPLAIN (COSTS OFF) SELECT k, a.v, b.v, c.v {from}")).into_iter().flatten().collect();
    let want = [
        "Append",
        "  ->  Hash Full Join",
        "        Hash Cond: (COALESCE(a_1.k, b_1.k) = c_1.k)",
        "        ->  Hash Full Join",
        "              Hash Cond: (a_1.k = b_1.k)",
        "              ->  Seq Scan on a1 a_1",
        "              ->  Hash",
        "                    ->  Seq Scan on b1 b_1",
        "        ->  Hash",
        "              ->  Seq Scan on c1 c_1",
        "  ->  Hash Full Join",
        "        Hash Cond: (COALESCE(a_2.k, b_2.k) = c_2.k)",
        "        ->  Hash Full Join",
        "              Hash Cond: (a_2.k = b_2.k)",
        "              ->  Seq Scan on a2 a_2",
        "              ->  Hash",
        "                    ->  Seq Scan on b2 b_2",
        "        ->  Hash",
        "              ->  Seq Scan on c2 c_2",
    ];
    assert_eq!(plan, want.map(Datum::text));
    let found = rows(&mut s, &format!("SELECT count(*), sum(k), sum(a.v), sum(b.v), sum(c.v) {from}"));
    assert_eq!(found, vec![[14, 122, 90, 63, 30].map(Datum::Int8).to_vec()]);
}

/// A comparison of text columns names no collation and still matches the key's default one. The plan is
/// PostgreSQL 18.6's.
#[test]
fn text_keys_of_the_default_collation_are_joined_by_pairs() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE plt1 (c text) PARTITION BY LIST (c);
        CREATE TABLE plt1_p1 PARTITION OF plt1 FOR VALUES IN ('a');
        CREATE TABLE plt1_p2 PARTITION OF plt1 FOR VALUES IN ('b');
        CREATE TABLE plt2 (c text) PARTITION BY LIST (c);
        CREATE TABLE plt2_p1 PARTITION OF plt2 FOR VALUES IN ('a');
        CREATE TABLE plt2_p2 PARTITION OF plt2 FOR VALUES IN ('b');
        INSERT INTO plt1 SELECT CASE WHEN i % 2 = 0 THEN 'a' ELSE 'b' END FROM generate_series(1, 100) i;
        INSERT INTO plt2 SELECT CASE WHEN i % 2 = 0 THEN 'a' ELSE 'b' END FROM generate_series(1, 50) i;
        ANALYZE;
        SET enable_partitionwise_join = on");
    let plan: Vec<Datum> = rows(&mut s, "EXPLAIN (COSTS OFF) SELECT * FROM plt1 t1, plt2 t2 WHERE t1.c = t2.c")
        .into_iter()
        .flatten()
        .collect();
    let want = [
        "Append",
        "  ->  Hash Join",
        "        Hash Cond: (t1_1.c = t2_1.c)",
        "        ->  Seq Scan on plt1_p1 t1_1",
        "        ->  Hash",
        "              ->  Seq Scan on plt2_p1 t2_1",
        "  ->  Hash Join",
        "        Hash Cond: (t1_2.c = t2_2.c)",
        "        ->  Seq Scan on plt1_p2 t1_2",
        "        ->  Hash",
        "              ->  Seq Scan on plt2_p2 t2_2",
    ];
    assert_eq!(plan, want.map(Datum::text));
}
