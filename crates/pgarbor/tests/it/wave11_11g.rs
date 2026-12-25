//! Wave 11G integration tests for `partition_join:643` (`FULL JOIN ... USING(a,b) GROUP BY 1, 2`
//! partial partitionwise grouping matching PG 18.7 `set_joinrel_partition_key_exprs`,
//! `group_by_has_partkey`, `cost_group`, and `cost_merge_append`).

use crate::support;

use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn explain_lines(s: &mut pgarbor::Session, sql: &str) -> Vec<String> {
    rows(s, sql)
        .into_iter()
        .flatten()
        .map(|d| match d {
            Datum::Text(t) => t,
            other => panic!("expected text line in EXPLAIN output, got {other:?}"),
        })
        .collect()
}

fn setup_prt1_prt2(s: &mut pgarbor::Session) {
    execute(
        s,
        "SET enable_partitionwise_join = on;
         SET max_parallel_workers_per_gather = 0;
         CREATE TABLE prt1 (a int, b int, c varchar) PARTITION BY RANGE(a);
         CREATE TABLE prt1_p1 PARTITION OF prt1 FOR VALUES FROM (0) TO (250);
         CREATE TABLE prt1_p3 PARTITION OF prt1 FOR VALUES FROM (500) TO (600);
         CREATE TABLE prt1_p2 PARTITION OF prt1 FOR VALUES FROM (250) TO (500);
         INSERT INTO prt1 SELECT i, i % 25, to_char(i, 'FM0000') FROM generate_series(0, 599) i WHERE i % 2 = 0;
         CREATE INDEX iprt1_p1_a on prt1_p1(a);
         CREATE INDEX iprt1_p2_a on prt1_p2(a);
         CREATE INDEX iprt1_p3_a on prt1_p3(a);
         ANALYZE prt1;
         CREATE TABLE prt2 (a int, b int, c varchar) PARTITION BY RANGE(b);
         CREATE TABLE prt2_p1 PARTITION OF prt2 FOR VALUES FROM (0) TO (250);
         CREATE TABLE prt2_p2 PARTITION OF prt2 FOR VALUES FROM (250) TO (500);
         CREATE TABLE prt2_p3 PARTITION OF prt2 FOR VALUES FROM (500) TO (600);
         INSERT INTO prt2 SELECT i % 25, i, to_char(i, 'FM0000') FROM generate_series(0, 599) i WHERE i % 3 = 0;
         CREATE INDEX iprt2_p1_b on prt2_p1(b);
         CREATE INDEX iprt2_p2_b on prt2_p2(b);
         CREATE INDEX iprt2_p3_b on prt2_p3(b);
         ANALYZE prt2;",
    );
}

/// `partition_join:643`: PG 18.7 emits `Group -> Merge Append -> [Group -> Sort -> Merge Full Join]`
/// because `FULL JOIN` puts `COALESCE` partition keys in `nullable_partexprs` (leaving `partexprs`
/// empty), so `group_by_has_partkey` returns false and grouping runs as partial partitionwise agg.
#[test]
fn partition_join_643_full_join_group_by_emits_outer_group_and_merge_append() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    setup_prt1_prt2(&mut s);
    execute(
        &mut s,
        "SET enable_partitionwise_aggregate = on;
         SET enable_hashjoin = off;",
    );
    let query = "SELECT a, b FROM prt1 FULL JOIN prt2 p2(b,a,c) USING(a,b) \
        WHERE a BETWEEN 490 AND 510 GROUP BY 1, 2 ORDER BY 1, 2";
    let plan = explain_lines(&mut s, &format!("EXPLAIN (COSTS OFF) {query}"));
    let expected = vec![
        "Group",
        "  Group Key: (COALESCE(prt1.a, p2.a)), (COALESCE(prt1.b, p2.b))",
        "  ->  Merge Append",
        "        Sort Key: (COALESCE(prt1.a, p2.a)), (COALESCE(prt1.b, p2.b))",
        "        ->  Group",
        "              Group Key: (COALESCE(prt1.a, p2.a)), (COALESCE(prt1.b, p2.b))",
        "              ->  Sort",
        "                    Sort Key: (COALESCE(prt1.a, p2.a)), (COALESCE(prt1.b, p2.b))",
        "                    ->  Merge Full Join",
        "                          Merge Cond: ((prt1.a = p2.a) AND (prt1.b = p2.b))",
        "                          Filter: ((COALESCE(prt1.a, p2.a) >= 490) AND (COALESCE(prt1.a, p2.a) <= 510))",
        "                          ->  Sort",
        "                                Sort Key: prt1.a, prt1.b",
        "                                ->  Seq Scan on prt1_p1 prt1",
        "                          ->  Sort",
        "                                Sort Key: p2.a, p2.b",
        "                                ->  Seq Scan on prt2_p1 p2",
        "        ->  Group",
        "              Group Key: (COALESCE(prt1_1.a, p2_1.a)), (COALESCE(prt1_1.b, p2_1.b))",
        "              ->  Sort",
        "                    Sort Key: (COALESCE(prt1_1.a, p2_1.a)), (COALESCE(prt1_1.b, p2_1.b))",
        "                    ->  Merge Full Join",
        "                          Merge Cond: ((prt1_1.a = p2_1.a) AND (prt1_1.b = p2_1.b))",
        "                          Filter: ((COALESCE(prt1_1.a, p2_1.a) >= 490) AND (COALESCE(prt1_1.a, p2_1.a) <= 510))",
        "                          ->  Sort",
        "                                Sort Key: prt1_1.a, prt1_1.b",
        "                                ->  Seq Scan on prt1_p2 prt1_1",
        "                          ->  Sort",
        "                                Sort Key: p2_1.a, p2_1.b",
        "                                ->  Seq Scan on prt2_p2 p2_1",
        "        ->  Group",
        "              Group Key: (COALESCE(prt1_2.a, p2_2.a)), (COALESCE(prt1_2.b, p2_2.b))",
        "              ->  Sort",
        "                    Sort Key: (COALESCE(prt1_2.a, p2_2.a)), (COALESCE(prt1_2.b, p2_2.b))",
        "                    ->  Merge Full Join",
        "                          Merge Cond: ((prt1_2.a = p2_2.a) AND (prt1_2.b = p2_2.b))",
        "                          Filter: ((COALESCE(prt1_2.a, p2_2.a) >= 490) AND (COALESCE(prt1_2.a, p2_2.a) <= 510))",
        "                          ->  Sort",
        "                                Sort Key: prt1_2.a, prt1_2.b",
        "                                ->  Seq Scan on prt1_p3 prt1_2",
        "                          ->  Sort",
        "                                Sort Key: p2_2.a, p2_2.b",
        "                                ->  Seq Scan on prt2_p3 p2_2",
    ];
    assert_eq!(plan, expected, "unexpected plan:\n{}", plan.join("\n"));

    let out = rows(&mut s, query);
    assert_eq!(
        out,
        vec![
            vec![Datum::Int4(490), Datum::Int4(15)],
            vec![Datum::Int4(492), Datum::Int4(17)],
            vec![Datum::Int4(494), Datum::Int4(19)],
            vec![Datum::Int4(495), Datum::Int4(20)],
            vec![Datum::Int4(496), Datum::Int4(21)],
            vec![Datum::Int4(498), Datum::Int4(23)],
            vec![Datum::Int4(500), Datum::Int4(0)],
            vec![Datum::Int4(501), Datum::Int4(1)],
            vec![Datum::Int4(502), Datum::Int4(2)],
            vec![Datum::Int4(504), Datum::Int4(4)],
            vec![Datum::Int4(506), Datum::Int4(6)],
            vec![Datum::Int4(507), Datum::Int4(7)],
            vec![Datum::Int4(508), Datum::Int4(8)],
            vec![Datum::Int4(510), Datum::Int4(10)],
        ]
    );
}
