//! Sub-selects, grouping sets and window functions; the expected values are PostgreSQL 18.6's.
use crate::support;
use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn text(rows: Vec<Vec<Datum>>) -> Vec<String> {
    rows.into_iter()
        .map(|row| match row.first() {
            Some(Datum::Text(line)) => line.to_string(),
            other => format!("{other:?}"),
        })
        .collect()
}

#[test]
fn grouping_of_an_outer_level_and_direct_arguments_under_rollup() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let sql = "SELECT (SELECT grouping(v.a)) FROM (VALUES (1), (2)) v(a) GROUP BY ROLLUP (a) ORDER BY 1";
    assert_eq!(rows(&mut s, sql), vec![vec![Datum::Int4(0)], vec![Datum::Int4(0)], vec![Datum::Int4(1)]]);
    let sql = "SELECT rank(a) WITHIN GROUP (ORDER BY b) FROM (VALUES (1, 1), (1, 4), (3, 2)) v(a, b) \
               GROUP BY ROLLUP (a) ORDER BY a";
    assert_eq!(rows(&mut s, sql), vec![vec![Datum::Int8(1)], vec![Datum::Int8(2)], vec![Datum::Int8(4)]]);
}

#[test]
fn any_with_an_operator_across_types() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE FUNCTION int8_text_eq(int8, text) RETURNS boolean LANGUAGE sql AS 'SELECT $1::text = $2'");
    execute(&mut s, "CREATE OPERATOR = (procedure = int8_text_eq, leftarg = int8, rightarg = text)");
    let sql = "SELECT q FROM (VALUES (123::int8), (4)) v(q) WHERE q IN (SELECT '123'::text)";
    assert_eq!(rows(&mut s, sql), vec![vec![Datum::Int8(123)]]);
}

#[test]
fn conditions_on_a_sub_select_under_a_window() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE e (d text, n int)");
    let sql = "EXPLAIN (COSTS OFF) SELECT * FROM (SELECT d, row_number() OVER (PARTITION BY d ORDER BY n) r FROM e) s \
               WHERE r < 3";
    let plan = text(rows(&mut s, sql));
    assert_eq!(
        plan.iter().map(|line| line.trim()).collect::<Vec<_>>(),
        [
            "Subquery Scan on s",
            "->  WindowAgg",
            "Window: w1 AS (PARTITION BY e.d ORDER BY e.n ROWS UNBOUNDED PRECEDING)",
            // Each partition ends at the first row past the condition.
            "Run Condition: (row_number() OVER w1 < 3)",
            "->  Sort",
            "Sort Key: e.d, e.n",
            "->  Seq Scan on e",
        ]
    );
    execute(&mut s, "INSERT INTO e VALUES ('a', 1), ('a', 2), ('a', 3), ('b', 4)");
    let kept = "SELECT n FROM (SELECT d, n, row_number() OVER (PARTITION BY d ORDER BY n) r FROM e) s WHERE r < 3";
    assert_eq!(rows(&mut s, kept), vec![vec![Datum::Int4(1)], vec![Datum::Int4(2)], vec![Datum::Int4(4)]]);
    // A partition key repeated by ORDER BY is sorted once, in that direction.
    let repeated = "EXPLAIN (COSTS OFF) SELECT row_number() OVER (PARTITION BY n ORDER BY n DESC) FROM e";
    let plan = text(rows(&mut s, repeated));
    assert!(plan.iter().any(|line| line.trim() == "Sort Key: n DESC"), "{plan:?}");
}

/// A VIRTUAL generated column is NULL where an outer join or a grouping set makes it so, whatever its expression.
#[test]
fn virtual_columns_under_outer_joins_and_grouping_sets() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE g (a int, b int GENERATED ALWAYS AS (a * 2), c int GENERATED ALWAYS AS (10 + 10))");
    execute(&mut s, "INSERT INTO g VALUES (1), (2)");
    let sql = "SELECT t2.b, t2.c FROM g t1 LEFT JOIN g t2 ON false";
    assert_eq!(rows(&mut s, sql), vec![vec![Datum::Null, Datum::Null]; 2]);
    let sql = "SELECT c, b FROM g GROUP BY GROUPING SETS (c, b) HAVING c = 20";
    assert_eq!(rows(&mut s, sql), vec![vec![Datum::Int4(20), Datum::Null]]);
}

/// A grouping expression that `ORDER BY` names, wherever it names it, is sorted in that direction for the grouping.
#[test]
fn grouping_sorts_in_the_direction_order_by_asks_for() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (a int, b int)");
    execute(&mut s, "SET enable_hashagg = off");
    let sql = "EXPLAIN (COSTS OFF) SELECT a, count(*) FROM t GROUP BY a ORDER BY count(*), a DESC";
    let plan = text(rows(&mut s, sql));
    assert!(plan.iter().any(|line| line.trim() == "Sort Key: a DESC"), "{plan:?}");
}

/// Set-returning functions over no rows leave nothing to join: the whole join is a `Result` that never runs.
#[test]
fn set_returning_functions_over_no_rows_make_the_join_empty() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE f (id int)");
    let sql = "EXPLAIN (COSTS OFF) SELECT * FROM f, (SELECT unnest(ARRAY[1,2]) FROM f WHERE false OFFSET 0) ss";
    let plan = text(rows(&mut s, sql));
    assert_eq!(plan.iter().map(|l| l.trim()).collect::<Vec<_>>(), ["Result", "One-Time Filter: false"]);
}

/// The scan of a sub-query that hands on fewer columns than the sub-query returns is shown, also over a sort.
#[test]
fn a_sub_query_scan_that_drops_columns_is_shown() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE em (empno int, salary int)");
    let sql = "EXPLAIN (COSTS OFF) SELECT empno FROM (SELECT empno, salary FROM em ORDER BY empno OFFSET 0) e";
    let plan = text(rows(&mut s, sql));
    assert_eq!(plan.first().map(String::as_str), Some("Subquery Scan on e"), "{plan:?}");
}

/// Where an InitPlan answers `max`, a sort above names its output.
#[test]
fn sort_keys_over_an_index_answered_max_name_the_initplan() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE mm (a int)");
    execute(&mut s, "CREATE INDEX ON mm (a)");
    execute(&mut s, "INSERT INTO mm SELECT g FROM generate_series(1, 3000) g");
    execute(&mut s, "ANALYZE mm");
    let plan = text(rows(&mut s, "EXPLAIN (COSTS OFF) SELECT max(a) FROM mm ORDER BY 1"));
    assert!(plan.iter().any(|line| line.trim() == "Sort Key: ((InitPlan 1).col1)"), "{plan:?}");
}

/// Two grouping expressions that are the same are sorted by once.
#[test]
fn a_rollup_sorts_by_a_repeated_grouping_expression_once() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    // PostgreSQL 18.7 hashes these sets; without hashing it sorts them.
    execute(&mut s, "SET enable_hashagg = off");
    let sql = "EXPLAIN (COSTS OFF) SELECT g AS a, g AS b FROM generate_series(1,3) g GROUP BY a, ROLLUP (b)";
    let plan = text(rows(&mut s, sql));
    assert!(plan.iter().any(|line| line.trim() == "Sort Key: g"), "{plan:?}");
}

#[test]
fn a_column_that_only_orders_the_result_keeps_the_scan_of_a_sub_select() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE d (x int, y int, z int)");
    let sql = "EXPLAIN (COSTS OFF) SELECT x, y FROM (SELECT * FROM d ORDER BY x, z, y) s ORDER BY y, x, z";
    let plan = text(rows(&mut s, sql));
    // PostgreSQL 18.7: `z` is resjunk here and not in the sub-select, so the scan is not trivial.
    assert_eq!(
        plan.iter().map(|line| line.trim()).collect::<Vec<_>>(),
        [
            "Sort",
            "Sort Key: s.y, s.x, s.z",
            "->  Subquery Scan on s",
            "->  Sort",
            "Sort Key: d.x, d.z, d.y",
            "->  Seq Scan on d",
        ]
    );
}

#[test]
fn init_plans_of_a_sub_select_are_shown_inside_its_scan() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE e (n int)");
    let sql = "EXPLAIN (COSTS OFF) SELECT * FROM (SELECT n, count((SELECT 1)) OVER (ORDER BY n DESC) c FROM e) s \
               WHERE c = 1";
    let plan = text(rows(&mut s, sql));
    // PostgreSQL 18.7.
    assert_eq!(
        plan.iter().map(|line| line.trim()).collect::<Vec<_>>(),
        [
            "Subquery Scan on s",
            "Filter: (s.c = 1)",
            "->  WindowAgg",
            "Window: w1 AS (ORDER BY e.n)",
            "InitPlan 1",
            "->  Result",
            "->  Sort",
            "Sort Key: e.n DESC",
            "->  Seq Scan on e",
        ]
    );
}
