//! Sub-selects in the arguments, conditions and keys of aggregates, grouping and window functions. Results are those of
//! PostgreSQL 18.6.
use crate::support::{execute, rows, session};
use pgarbor::Database;
use pgarbor_types::Datum;

const TABLES: &str = "
    CREATE TABLE o (id int PRIMARY KEY, n int);
    INSERT INTO o VALUES (1, 3), (2, 2), (3, 0), (4, 2), (5, 2);
    CREATE TABLE t (a int, b int);
    INSERT INTO t SELECT i, i % 3 FROM generate_series(1, 9) i";

#[test]
fn sub_selects_work_wherever_a_group_is_formed() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, TABLES);
    for (query, expected) in [
        (
            "SELECT ROW(sum((SELECT max(n) FROM o WHERE id <= t.a)) + (SELECT count(*) FROM o), count(DISTINCT (SELECT n FROM o WHERE id = t.a)))::text FROM t",
            "(32,3)",
        ),
        (
            "SELECT ROW(count(*) FILTER (WHERE (SELECT n FROM o WHERE id = t.a) > 1), bool_or(a IN (SELECT id FROM o)))::text FROM t",
            "(4,t)",
        ),
        (
            "SELECT string_agg(a::text, ',' ORDER BY (SELECT n FROM o WHERE id = t.a), a) FROM t",
            "3,2,4,5,1,6,7,8,9",
        ),
        (
            "SELECT percentile_disc((SELECT 0.5)) WITHIN GROUP (ORDER BY (SELECT n FROM o WHERE id = t.a))::text FROM t",
            "2",
        ),
        (
            "SELECT ROW((SELECT n FROM o WHERE id = t.a), count(*), sum(a))::text FROM t GROUP BY (SELECT n FROM o WHERE id = t.a) ORDER BY (SELECT n FROM o WHERE id = t.a)",
            "(0,1,3) (2,3,11) (3,1,1) (,4,30)",
        ),
        (
            "SELECT ROW(b, (SELECT n FROM o WHERE id = t.b), count(*))::text FROM t GROUP BY GROUPING SETS ((b, (SELECT n FROM o WHERE id = t.b)), (b), ()) ORDER BY b, 1",
            "(0,,3) (0,,3) (1,,3) (1,3,3) (2,,3) (2,2,3) (,,9)",
        ),
        (
            "SELECT ROW(b, max((SELECT n FROM o WHERE id = t.a)))::text FROM t GROUP BY b HAVING max((SELECT n FROM o WHERE id = t.a)) > 2 AND EXISTS (SELECT FROM o WHERE id = t.b) ORDER BY b",
            "(1,3)",
        ),
        (
            "SELECT ROW(a, rank() OVER (PARTITION BY (SELECT n FROM o WHERE id = t.a) ORDER BY (SELECT id FROM o WHERE id = t.b) NULLS FIRST, a))::text FROM t ORDER BY a",
            "(1,1) (2,2) (3,1) (4,1) (5,3) (6,1) (7,3) (8,4) (9,2)",
        ),
        (
            "SELECT ROW(a, sum((SELECT n FROM o WHERE id = t.a)) OVER (ORDER BY a ROWS BETWEEN (SELECT 1) PRECEDING AND (SELECT 1) FOLLOWING))::text FROM t ORDER BY a",
            "(1,5) (2,5) (3,4) (4,4) (5,4) (6,2) (7,) (8,) (9,)",
        ),
        (
            "SELECT ROW(b, sum(count(*)) OVER (ORDER BY (SELECT n FROM o WHERE id = t.b)))::text FROM t GROUP BY b ORDER BY b",
            "(0,9) (1,6) (2,3)",
        ),
        (
            "SELECT ROW(b, (SELECT sum(t.a + o.id) FROM o), l.s)::text FROM t, LATERAL (SELECT sum((SELECT n FROM o WHERE id = x.a + t.a)) AS s FROM t x WHERE x.b = t.b) l WHERE a < 4 ORDER BY a",
            "(1,20,4) (2,25,2) (0,30,)",
        ),
    ] {
        let rows = rows(&mut s, query);
        let words = rows.iter().map(|row| match row.as_slice() {
            [Datum::Text(word)] => word.as_str(),
            other => panic!("expected one text column from {query}: {other:?}"),
        });
        assert_eq!(words.collect::<Vec<_>>().join(" "), expected, "{query}");
    }
}

#[test]
fn explain_shows_the_sub_plan_of_an_argument() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, TABLES);
    let query = "EXPLAIN (VERBOSE, COSTS OFF) SELECT sum((SELECT n FROM o WHERE id = t.a)) FROM t";
    let plan = rows(&mut s, query);
    let lines: Vec<&str> = plan.iter().map(|row| match row.as_slice() {
        [Datum::Text(line)] => line.as_str(),
        other => panic!("expected a line of text: {other:?}"),
    }).collect();
    let expected = [
        "Aggregate",
        "  Output: sum((SubPlan 1))",
        "  ->  Seq Scan on public.t",
        "        Output: t.a, t.b",
        "  SubPlan 1",
        "    ->  Index Scan using o_pkey on public.o",
        "          Output: o.n",
        "          Index Cond: (o.id = t.a)",
    ];
    assert_eq!(lines, expected);
}
