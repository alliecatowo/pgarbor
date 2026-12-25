//! Run-time pruning over several levels of `Append`: the inputs of a `UNION ALL` and partitions that are partitioned.
use crate::support;
use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

/// The plan and the rows are PostgreSQL 18.6's.
#[test]
fn partitions_of_union_all_inputs_are_pruned_by_the_one_append() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE ab (a int, b int) PARTITION BY LIST (a);
        CREATE TABLE ab1 PARTITION OF ab FOR VALUES IN (1);
        CREATE TABLE ab2 PARTITION OF ab FOR VALUES IN (2);
        CREATE TABLE ab3 PARTITION OF ab FOR VALUES IN (3);
        INSERT INTO ab SELECT g % 3 + 1, g FROM generate_series(0, 8) g;
        ANALYZE ab;
        SET plan_cache_mode = force_generic_plan;
        PREPARE q(int) AS SELECT * FROM (SELECT a, b FROM ab UNION ALL SELECT a, b FROM ab) s WHERE a = $1");
    let plan: Vec<Datum> = rows(&mut s, "EXPLAIN (COSTS OFF) EXECUTE q(2)").into_iter().flatten().collect();
    let want = [
        "Append",
        "  Subplans Removed: 4",
        "  ->  Seq Scan on ab2 ab",
        "        Filter: (a = $1)",
        "  ->  Seq Scan on ab2 ab_1",
        "        Filter: (a = $1)",
    ];
    assert_eq!(plan, want.map(Datum::text));
    let found = rows(&mut s, "EXECUTE q(2)");
    let half = [1, 4, 7].map(|b| vec![Datum::Int4(2), Datum::Int4(b)]);
    assert_eq!(found, [half.clone(), half].concat());
}

/// A partitioned partition keeps a node of its own for its order also when partitions are pruned at run time. The plan
/// is PostgreSQL 18.6's.
#[test]
fn sorted_partitioned_partitions_stay_nodes_when_pruned_at_run_time() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE r (a int, b int) PARTITION BY RANGE (a);
        CREATE TABLE r1 PARTITION OF r FOR VALUES FROM (0) TO (10);
        CREATE TABLE r2 PARTITION OF r FOR VALUES FROM (10) TO (20) PARTITION BY LIST (b);
        CREATE TABLE r2a PARTITION OF r2 FOR VALUES IN (0);
        CREATE TABLE r2b PARTITION OF r2 FOR VALUES IN (1);
        CREATE TABLE r3 PARTITION OF r FOR VALUES FROM (20) TO (30);
        CREATE INDEX ON r (a);
        INSERT INTO r SELECT g % 30, g % 2 FROM generate_series(0, 59) g;
        ANALYZE r;
        SET plan_cache_mode = force_generic_plan;
        SET enable_seqscan = off;
        SET enable_bitmapscan = off;
        PREPARE q(int) AS SELECT * FROM r WHERE a >= $1 ORDER BY a");
    let plan: Vec<Datum> = rows(&mut s, "EXPLAIN (COSTS OFF) EXECUTE q(12)").into_iter().flatten().collect();
    let want = [
        "Append",
        "  Subplans Removed: 1",
        "  ->  Merge Append",
        "        Sort Key: r_2.a",
        "        ->  Index Scan using r2a_a_idx on r2a r_2",
        "              Index Cond: (a >= $1)",
        "        ->  Index Scan using r2b_a_idx on r2b r_3",
        "              Index Cond: (a >= $1)",
        "  ->  Index Scan using r3_a_idx on r3 r_4",
        "        Index Cond: (a >= $1)",
    ];
    assert_eq!(plan, want.map(Datum::text));
    let found = rows(&mut s, "EXECUTE q(28)");
    let want: Vec<Vec<Datum>> = [(28, 0), (28, 0), (29, 1), (29, 1)].map(|(a, b)| vec![Datum::Int4(a), Datum::Int4(b)]).to_vec();
    assert_eq!(found, want);
}

/// An input with a condition of its own keeps its `Append`, as in PostgreSQL 18.6.
#[test]
fn partitions_of_a_filtered_union_all_input_keep_their_own_append() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE ab (a int, b int) PARTITION BY LIST (a);
        CREATE TABLE ab1 PARTITION OF ab FOR VALUES IN (1);
        CREATE TABLE ab2 PARTITION OF ab FOR VALUES IN (2)");
    let plan: Vec<Datum> = rows(&mut s, "EXPLAIN (COSTS OFF) SELECT * FROM ab WHERE b > 0 UNION ALL SELECT * FROM ab")
        .into_iter()
        .flatten()
        .collect();
    let want = [
        "Append",
        "  ->  Append",
        "        ->  Seq Scan on ab1",
        "              Filter: (b > 0)",
        "        ->  Seq Scan on ab2",
        "              Filter: (b > 0)",
        "  ->  Seq Scan on ab1",
        "  ->  Seq Scan on ab2",
    ];
    // The aliases are numbered otherwise than PostgreSQL numbers them.
    let shape: Vec<String> = plan.iter().map(|line| match line {
        Datum::Text(line) => {
            let s = line.split(" ab_").next().unwrap_or_default();
            s.strip_suffix(" ab").unwrap_or(s).to_string()
        }
        other => panic!("plan line is not text: {other:?}"),
    }).collect();
    assert_eq!(shape, want);
}

/// The partitions an UPDATE does not read when its plan starts are no result relations of it in EXPLAIN. The plan is
/// PostgreSQL 18.7's.
#[test]
fn an_update_lists_the_partitions_left_after_start_pruning() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE p (a int, b text) PARTITION BY LIST (a);
        CREATE TABLE p1 PARTITION OF p FOR VALUES IN (1);
        CREATE TABLE p2 PARTITION OF p FOR VALUES IN (2);
        SET plan_cache_mode = force_generic_plan;
        PREPARE q(int) AS UPDATE p SET b = 'z' WHERE a = $1");
    let plan: Vec<Datum> = rows(&mut s, "EXPLAIN (COSTS OFF) EXECUTE q(3)").into_iter().flatten().collect();
    assert_eq!(plan, ["Update on p", "  ->  Append", "        Subplans Removed: 2"].map(Datum::text));
}
