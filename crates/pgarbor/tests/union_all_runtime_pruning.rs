//! The partitions that the inputs of a `UNION ALL` read are inputs of its one `Append`, which leaves them out at run time.
mod support;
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
