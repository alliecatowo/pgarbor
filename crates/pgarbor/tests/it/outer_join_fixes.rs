//! Outer join fixes of PostgreSQL 18.7. Expected values are those of an 18.7 server.
use crate::support;
use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

#[test]
fn the_whole_row_of_an_unmatched_join_alias_is_null() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for join in ["CROSS JOIN", "FULL JOIN", "LEFT JOIN"] {
        let on = if join == "CROSS JOIN" { "" } else { " ON true" };
        let sql = format!(
            "SELECT to_jsonb(j) IS NULL FROM (VALUES (0), (1)) AS l(x) \
             LEFT JOIN ((VALUES (1)) AS a(y) {join} (VALUES (2)) AS b(z){on}) AS j ON l.x = 1 ORDER BY l.x"
        );
        assert_eq!(rows(&mut s, &sql), vec![vec![Datum::Bool(true)], vec![Datum::Bool(false)]], "{join}");
    }
    // A matched row of NULL columns is not NULL.
    let sql = "SELECT to_jsonb(j) IS NULL FROM (VALUES (0)) AS l(x) \
               LEFT JOIN ((VALUES (NULL::int4)) AS a(y) CROSS JOIN (VALUES (NULL::int4)) AS b(z)) AS j ON true";
    assert_eq!(rows(&mut s, sql), vec![vec![Datum::Bool(false)]]);
    let sql = "SELECT to_jsonb(j) IS NULL FROM ((VALUES (1)) AS a(y) CROSS JOIN (VALUES (2)) AS b(z)) AS j \
               RIGHT JOIN (VALUES (0)) AS l(x) ON false";
    assert_eq!(rows(&mut s, sql), vec![vec![Datum::Bool(true)]]);
}

/// PostgreSQL 18.7: a constant on the kept side does not remove the condition of a join that another may move above.
#[test]
fn a_constant_does_not_drop_the_condition_of_a_reassociated_outer_join() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE zt1(f1 int PRIMARY KEY); CREATE TABLE zt2(f2 int PRIMARY KEY);
        CREATE TABLE zt3(f3 int PRIMARY KEY); INSERT INTO zt1 VALUES (53); INSERT INTO zt2 VALUES (53); ANALYZE");
    let found = rows(&mut s, "SELECT * FROM zt1 LEFT JOIN zt2 ON zt1.f1 = f2 LEFT JOIN zt3 ON f2 = f3 \
        LEFT JOIN zt1 zt1b ON f3 = zt1b.f1 WHERE zt1.f1 = 53");
    assert_eq!(found, vec![vec![Datum::Int4(53), Datum::Int4(53), Datum::Null, Datum::Null]]);
}

/// PostgreSQL 18.7: the `=` of a `CASE x WHEN` that compares `x` under another type's equality than it is grouped by
/// stays above the grouping.
#[test]
fn a_case_that_compares_a_grouping_key_as_another_type_is_not_pushed_below_it() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE pdt(id int)");
    let plan = rows(&mut s, "EXPLAIN (COSTS OFF) SELECT * FROM (SELECT DISTINCT id FROM pdt) s \
        WHERE (CASE id::oid WHEN 1 THEN 1 ELSE 0 END) = 1");
    assert!(matches!(plan.first().and_then(|r| r.first()), Some(Datum::Text(top)) if top.starts_with("Subquery Scan")), "{plan:?}");
}

/// PostgreSQL 18.7: a LATERAL item inside a parenthesized join on the right of an outer join reads the left side.
#[test]
fn a_parenthesized_join_passes_lateral_references_to_the_left_side() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    let found = rows(&mut s, "SELECT j.a, j.c FROM (VALUES (0)) AS l(x) \
        LEFT JOIN (LATERAL (VALUES (l.x)) AS v(a) CROSS JOIN (VALUES (7)) AS w(c)) AS j ON true");
    assert_eq!(found, vec![vec![Datum::Int4(0), Datum::Int4(7)]]);
}

/// PostgreSQL 18.7: the condition of an outer join rejects the NULLs that a join inside its nullable side makes, and
/// two constants for one column of it leave no partner.
#[test]
fn the_condition_of_an_outer_join_reduces_the_joins_of_its_nullable_side() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE m(x int); CREATE TABLE c2(x int); INSERT INTO m VALUES (1);
        INSERT INTO c2 VALUES (1), (2); ANALYZE");
    let found = rows(&mut s, "SELECT * FROM (SELECT 1 AS y) l LEFT JOIN (m LEFT JOIN c2 ON true) \
        ON c2.x = l.y AND c2.x = 2");
    assert_eq!(found, vec![vec![Datum::Int4(1), Datum::Null, Datum::Null]]);
}

/// Shapes of PostgreSQL 18.7 fixes (join removal, antijoins from sub-links, placeholder sort keys) that need no change:
/// the rows are those of 18.7.
#[test]
fn rows_of_removed_joins_antijoins_and_placeholder_sort_keys() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE items(id int PRIMARY KEY, owner int); CREATE TABLE viewer(id int PRIMARY KEY);
        INSERT INTO items VALUES (1, 1), (2, 2); INSERT INTO viewer VALUES (1);
        CREATE TABLE i4(f1 int); INSERT INTO i4 VALUES (123456), (0); ANALYZE");
    let found = rows(&mut s, "SELECT count(*) FROM items LEFT JOIN viewer ON true WHERE items.owner = viewer.id");
    assert_eq!(found, vec![vec![Datum::Int8(1)]]);
    let found = rows(&mut s, "SELECT s.* FROM (VALUES (1)) v(z) LEFT JOIN (SELECT 123456 AS c, t1.f1 AS x FROM i4 t1 \
        WHERE NOT EXISTS (SELECT 1 FROM i4 t2 WHERE t2.f1 = t1.f1 + 1)) s ON true WHERE s.x = s.c");
    assert_eq!(found, vec![vec![Datum::Int4(123456), Datum::Int4(123456)]]);
    let found = rows(&mut s, "SELECT ss.x FROM i4 LEFT JOIN LATERAL (SELECT i4.f1 AS x OFFSET 0) ss ON true ORDER BY ss.x");
    assert_eq!(found, vec![vec![Datum::Int4(0)], vec![Datum::Int4(123456)]]);
}
