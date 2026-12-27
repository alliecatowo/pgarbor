//! Wave 2 planner-prepunion integration tests targeting PG 18.7 suites:
//! `union`, `inherit`, `merge`, `with`, `returning`, and PlaceHolderVars below outer joins.
//!
//! Register in `crates/pgarbor/tests/it/main.rs`:
//! `mod wave2_planner_prepunion;`

use crate::support::{execute, rows, session};
use pgarbor::Database;
use pgarbor_types::Datum;

#[test]
fn union_intersect_except_and_duplicate_column_names() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE u1(a int, b text); CREATE TABLE u2(x int, y text)");
    execute(&mut s, "INSERT INTO u1 VALUES (1, 'a'), (1, 'a'), (2, 'b')");
    execute(&mut s, "INSERT INTO u2 VALUES (1, 'a'), (3, 'c')");

    let got = rows(
        &mut s,
        "SELECT a, b FROM u1 UNION ALL SELECT x, y FROM u2 UNION ALL SELECT 4, 'd' ORDER BY 1, 2",
    );
    assert_eq!(got.len(), 6);

    let got = rows(&mut s, "SELECT a FROM u1 UNION SELECT x FROM u2 ORDER BY 1");
    assert_eq!(got, vec![vec![Datum::Int4(1)], vec![Datum::Int4(2)], vec![Datum::Int4(3)]]);

    let got = rows(&mut s, "SELECT a FROM u1 INTERSECT SELECT x FROM u2 ORDER BY 1");
    assert_eq!(got, vec![vec![Datum::Int4(1)]]);

    let got = rows(&mut s, "SELECT a FROM u1 EXCEPT ALL SELECT x FROM u2 ORDER BY 1");
    assert_eq!(got, vec![vec![Datum::Int4(1)], vec![Datum::Int4(2)]]);

    let got = rows(&mut s, "SELECT 7 AS p, 7 AS q UNION ALL SELECT 1, 2 ORDER BY 1, 2");
    assert_eq!(got, vec![vec![Datum::Int4(1), Datum::Int4(2)], vec![Datum::Int4(7), Datum::Int4(7)]]);
}

#[test]
fn inherit_and_partitioned_ordered_append() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE p(k int, v text) PARTITION BY RANGE (k)");
    execute(&mut s, "CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (10)");
    execute(&mut s, "CREATE TABLE p2 PARTITION OF p FOR VALUES FROM (10) TO (20)");
    execute(&mut s, "INSERT INTO p VALUES (15, 'hi'), (2, 'lo'), (11, 'mid')");

    let asc = rows(&mut s, "SELECT k FROM p ORDER BY k ASC");
    assert_eq!(asc, vec![vec![Datum::Int4(2)], vec![Datum::Int4(11)], vec![Datum::Int4(15)]]);

    let desc = rows(&mut s, "SELECT k FROM p ORDER BY k DESC");
    assert_eq!(desc, vec![vec![Datum::Int4(15)], vec![Datum::Int4(11)], vec![Datum::Int4(2)]]);
}

#[test]
fn merge_single_row_values_and_non_strict_recheck() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE mt(id int, v int)");
    execute(&mut s, "INSERT INTO mt VALUES (1, 10), (2, 20), (NULL, 30)");

    let got = rows(
        &mut s,
        "MERGE INTO mt USING (VALUES (1, 100)) AS s(id, v) ON mt.id = s.id \
         WHEN MATCHED THEN UPDATE SET v = s.v \
         WHEN NOT MATCHED THEN INSERT (id, v) VALUES (s.id, s.v) \
         RETURNING merge_action(), old.v, new.v",
    );
    assert_eq!(got, vec![vec![Datum::Text("UPDATE".into()), Datum::Int4(10), Datum::Int4(100)]]);

    let got = rows(
        &mut s,
        "MERGE INTO mt USING (VALUES (NULL::int, 99)) AS s(id, v) ON mt.id IS NOT DISTINCT FROM s.id \
         WHEN MATCHED THEN UPDATE SET v = s.v \
         WHEN NOT MATCHED BY SOURCE AND mt.id = 2 THEN DELETE \
         RETURNING merge_action(), new.id, new.v",
    );
    assert_eq!(got.len(), 2);
}

#[test]
fn with_recursive_union_and_union_all() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    let got = rows(
        &mut s,
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 4) SELECT n FROM r ORDER BY n",
    );
    assert_eq!(
        got,
        vec![vec![Datum::Int4(1)], vec![Datum::Int4(2)], vec![Datum::Int4(3)], vec![Datum::Int4(4)]]
    );

    let got = rows(
        &mut s,
        "WITH RECURSIVE d(n) AS (SELECT 1 UNION SELECT (n % 3) + 1 FROM d) SELECT n FROM d ORDER BY n",
    );
    assert_eq!(got, vec![vec![Datum::Int4(1)], vec![Datum::Int4(2)], vec![Datum::Int4(3)]]);
}

#[test]
fn subquery_placeholder_var_below_outer_join_and_returning() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE l(id int); CREATE TABLE r(id int, v int)");
    execute(&mut s, "INSERT INTO l VALUES (1), (2); INSERT INTO r VALUES (1, NULL)");

    let got = rows(
        &mut s,
        "SELECT l.id, s.x FROM l LEFT JOIN (SELECT id, coalesce(v, 0) AS x FROM r) s ON l.id = s.id ORDER BY l.id",
    );
    assert_eq!(
        got,
        vec![
            vec![Datum::Int4(1), Datum::Int4(0)],
            vec![Datum::Int4(2), Datum::Null],
        ]
    );

    let got = rows(
        &mut s,
        "SELECT l.id, s.c FROM l FULL JOIN (SELECT 1 AS id, 42 AS c) s ON l.id = s.id ORDER BY l.id",
    );
    assert_eq!(
        got,
        vec![
            vec![Datum::Int4(1), Datum::Int4(42)],
            vec![Datum::Int4(2), Datum::Null],
        ]
    );
}
