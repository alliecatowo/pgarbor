//! Anonymous record grouping keys across recursive CTEs, unknown `ROW` fields and whole rows.
//! Expected values were taken from PostgreSQL 18.6.

use pgarbor::Database;
use pgarbor_types::Datum;
use crate::support::{execute, rows, session};

fn sqlstate(s: &mut pgarbor::Session, sql: &str) -> String {
    match s.simple_query(sql) {
        Err(e) => e.sqlstate.code().to_string(),
        Ok(_) => panic!("expected an error for {sql}"),
    }
}

const TRIMMED: &str = "WITH RECURSIVE t(n,r) AS (SELECT 1, row('a'::char(1)) UNION ALL \
     SELECT n+1, row(repeat(' ', n)) FROM t WHERE n<3) ";
const WIDENED: &str = "WITH RECURSIVE t(n,r) AS (SELECT 1, row(1) UNION ALL \
     SELECT n+1, row(n, 'x'::text) FROM t WHERE n<3) ";

#[test]
fn recursive_cte_columns_drop_shapes_the_recursive_term_changes() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    // DISTINCT compares shapeless records value by value; grouping still needs a key, which they lack.
    assert_eq!(
        rows(&mut s, &format!("{TRIMMED}SELECT count(*) FROM (SELECT DISTINCT r FROM t WHERE n>1) u")),
        vec![vec![Datum::Int8(2)]]
    );
    assert_eq!(sqlstate(&mut s, &format!("{WIDENED}SELECT count(*) FROM t GROUP BY r")), "0A000");
    // Each column is copied into the next, so the first one's new shape reaches them all.
    let shifting = "WITH RECURSIVE t(n,a,b,c,d) AS (SELECT 1, row(1), row(1), row(1), row(1) UNION ALL \
                    SELECT n+1, row(n, 2), a, b, c FROM t WHERE n<6) ";
    for column in ["a", "b", "c", "d"] {
        let sql = format!("{shifting}SELECT count(*) FROM t GROUP BY {column}");
        assert_eq!(sqlstate(&mut s, &sql), "0A000", "{sql}");
    }
    assert_eq!(
        rows(&mut s, &format!("{shifting}SELECT d::text FROM t WHERE n=6")),
        vec![vec![Datum::Text("(2,2)".into())]]
    );
    // A shape that both terms share is kept, so the column can still be a key.
    assert_eq!(
        rows(
            &mut s,
            "WITH RECURSIVE t(n,a,b) AS (SELECT 1, row(1), row(2) UNION ALL \
             SELECT n+1, b, a FROM t WHERE n<3) SELECT count(*) FROM (SELECT DISTINCT a FROM t) u"
        ),
        vec![vec![Datum::Int8(2)]]
    );
}

#[test]
fn rows_with_unknown_fields_are_not_keys() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    // PG raises 42883 here; keying such a row is unsupported and must not return groups.
    for field in ["NULL", "'x'"] {
        let sql = format!("SELECT count(*) FROM (VALUES(1),(1),(2)) t(a) GROUP BY row(a,{field})");
        assert_eq!(sqlstate(&mut s, &sql), "0A000", "{sql}");
    }
}

#[test]
fn comparisons_of_shared_composite_types_are_looked_up_once() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE c0 AS (a int, b int)");
    // 2^40 paths lead to the innermost columns.
    for i in 1..=40 {
        execute(&mut s, &format!("CREATE TYPE c{i} AS (a c{p}, b c{p})", p = i - 1));
    }
    let sql = "SELECT count(*) FROM (VALUES (1),(1)) t(x) GROUP BY row(NULL::c40)";
    assert_eq!(rows(&mut s, sql), vec![vec![Datum::Int8(2)]]);
}

#[test]
fn whole_rows_group_by_every_supported_range_entry() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t(x int, y text)");
    execute(&mut s, "INSERT INTO t VALUES (1,'a'), (1,'a'), (2,'b')");
    for (from, want) in [
        ("(SELECT x FROM t ORDER BY y) w", &["(1)", "(2)"][..]),
        ("(SELECT DISTINCT ON (x) y FROM t ORDER BY x) w", &["(a)", "(b)"]),
        ("generate_series(1,2) w", &["1", "2"]),
        ("generate_series(1,2) WITH ORDINALITY AS w(a,b)", &["(1,1)", "(2,2)"]),
        ("ROWS FROM (generate_series(1,1), generate_series(1,2)) w", &["(,2)", "(1,1)"]),
        ("unnest(ARRAY[1,2], ARRAY['a']) w", &["(1,a)", "(2,)"]),
        ("(VALUES (1,'a'), (1,'a')) w", &["(1,a)"]),
        ("t, LATERAL (SELECT t.x, t.y) w", &["(1,a)", "(2,b)"]),
        ("(SELECT x, count(*) OVER (), y FROM t ORDER BY x + 1) w", &["(1,3,a)", "(2,3,b)"]),
        ("(SELECT x FROM t GROUP BY x, y HAVING count(*) > 0) w", &["(1)", "(2)"]),
        ("(SELECT generate_series(1,2) FROM t ORDER BY y) w", &["(1)", "(2)"]),
        ("(SELECT x FROM t UNION SELECT x FROM t) w", &["(1)", "(2)"]),
    ] {
        let sql = format!("SELECT w::text FROM {from} GROUP BY w ORDER BY 1");
        let want: Vec<_> = want.iter().map(|w| vec![Datum::Text((*w).into())]).collect();
        assert_eq!(rows(&mut s, &sql), want, "{sql}");
    }
}

#[test]
fn a_rows_from_member_takes_a_column_definition_list() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    let got = rows(&mut s, "SELECT * FROM ROWS FROM (json_to_record('{\"a\":1}') AS (a int), generate_series(2,2))");
    assert_eq!(got, vec![vec![Datum::Int4(1), Datum::Int4(2)]]);
}

#[test]
fn nested_composite_array_casts_are_multidimensional() {
    let db = Database::in_memory().expect("database");
    let mut s = db.session("main", Default::default()).expect("session");
    s.simple_query("CREATE TYPE pair AS (a int)").expect("type");
    for sql in [
        "SELECT array_dims(ARRAY[[ROW(1)], [ROW(2)]]::pair[]) = '[1:2][1:1]'",
        "SELECT array_dims(ARRAY[[[ROW(1)]], [[ROW(2)]]]::pair[]) = '[1:2][1:1][1:1]'",
        "SELECT array_dims(ARRAY[ARRAY[ROW(1)]::pair[], '{(2)}']::pair[]) = '[1:2][1:1]'",
    ] {
        s.simple_query(&format!("DO $$ BEGIN ASSERT ({sql}), 'dimensions'; END $$")).expect(sql);
    }
    assert_eq!(sqlstate(&mut s, "SELECT ARRAY[[ROW(1)], [ROW(2), ROW(3)]]::pair[]"), "2202E");
    assert_eq!(sqlstate(&mut s, "SELECT ARRAY[ARRAY[ROW(1)]::pair[], ROW(2)]::pair[]"), "42846");
}
