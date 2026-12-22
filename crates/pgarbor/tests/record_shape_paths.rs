//! Anonymous record shapes across recursive CTEs, hashed `IN` and unknown `ROW` fields. Expected
//! values and SQLSTATEs were taken from PostgreSQL 18.
mod support;
use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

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
    let t = Datum::Bool(true);
    assert_eq!(
        rows(&mut s, &format!("{TRIMMED}SELECT x.r=y.r FROM t x JOIN t y ON x.n=2 AND y.n=3")),
        vec![vec![Datum::Bool(false)]]
    );
    // PG returns 2; keying a shapeless record is unsupported, and must not merge the two rows.
    assert_eq!(
        sqlstate(&mut s, &format!("{TRIMMED}SELECT count(*) FROM (SELECT DISTINCT r FROM t WHERE n>1) u")),
        "0A000"
    );
    assert_eq!(rows(&mut s, &format!("{WIDENED}SELECT r=r FROM t")), vec![vec![t.clone()]; 3]);
    assert_eq!(
        rows(&mut s, &format!("{WIDENED}SELECT max(r)::text FROM t WHERE n>1")),
        vec![vec![Datum::Text("(2,x)".into())]]
    );
    // The loss of one column's shape reaches the columns the recursive term copies it into.
    assert_eq!(
        rows(
            &mut s,
            "WITH RECURSIVE t(n,a,b) AS (SELECT 1, row(1), row(1) UNION ALL \
             SELECT n+1, row(n, 2), a FROM t WHERE n<3) SELECT b=b FROM t"
        ),
        vec![vec![t]; 3]
    );
    // A shape that both terms share is kept, so the column can still be a key.
    assert_eq!(
        rows(
            &mut s,
            "WITH RECURSIVE t(n,r) AS (SELECT 1, row(1) UNION ALL SELECT n+1, row(1) FROM t WHERE n<3) \
             SELECT count(*) FROM (SELECT DISTINCT r FROM t) u"
        ),
        vec![vec![Datum::Int8(1)]]
    );
}

#[test]
fn record_in_subquery_compares_differing_shapes_row_by_row() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let dissimilar = |tested: &str, sub: &str| {
        format!("SELECT l.r IN (SELECT {sub}) FROM (SELECT row(y) AS r FROM (VALUES ({tested})) w(y)) l")
    };
    for sql in [
        dissimilar("'a '::text", "row(x::char(2)) FROM (VALUES ('a'),('b')) v(x)"),
        dissimilar("1", "row(x::int8) FROM (VALUES (1)) v(x)"),
    ] {
        assert_eq!(sqlstate(&mut s, &sql), "42804", "{sql}");
    }
    assert_eq!(
        rows(&mut s, &dissimilar("1", "row(x,1) FROM (VALUES (2),(3)) v(x)")),
        vec![vec![Datum::Bool(false)]]
    );
}

#[test]
fn rows_with_unknown_fields_are_not_comparable() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for sql in [
        "SELECT a=b FROM (SELECT row(1,NULL) AS a) l, (SELECT row(1,NULL) AS b) r",
        "SELECT row(1,NULL) = ANY(ARRAY[row(1,NULL)])",
    ] {
        assert_eq!(sqlstate(&mut s, sql), "42883", "{sql}");
    }
    // PG raises 42883 here; keying such a row is unsupported and must not return groups.
    for field in ["NULL", "'x'"] {
        let sql = format!("SELECT count(*) FROM (VALUES(1),(1),(2)) t(a) GROUP BY row(a,{field})");
        assert_eq!(sqlstate(&mut s, &sql), "0A000", "{sql}");
    }
}

#[test]
fn operators_are_resolved_column_by_column_as_postgres_does() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let null = |ty: &str| format!("(SELECT row(NULL::{ty}) a) l, (SELECT row(NULL::{ty}) b) r");
    for (op, ty) in [("=", "json"), ("=", "json[]"), ("<", "point"), ("<", "xid")] {
        let sql = format!("SELECT a {op} b FROM {}", null(ty));
        assert_eq!(s.simple_query(&sql).expect_err(&sql).sqlstate.code(), "42883", "{sql}");
    }
    let t = vec![vec![Datum::Bool(true)]];
    let f = vec![vec![Datum::Bool(false)]];
    assert_eq!(rows(&mut s, &format!("SELECT a = b FROM {}", null("xid"))), t);
    let sql = "SELECT a = b FROM (SELECT row(1, NULL::json) a) l, (SELECT row(2, NULL::json) b) r";
    assert_eq!(rows(&mut s, sql), f);
    // Each element of an array constructor keeps its own shape.
    for r in ["row('a'::bpchar)", "(SELECT row('a'::bpchar))"] {
        let sql = format!("SELECT r = ANY(ARRAY[row('a '::text), row('b'::bpchar)]) FROM (SELECT {r} AS r) s");
        assert_eq!(s.simple_query(&sql).expect_err(&sql).sqlstate.code(), "42804", "{sql}");
    }
    assert_eq!(rows(&mut s, "SELECT row('a'::bpchar) = ANY(ARRAY[row('a'::bpchar), row('b'::text)])"), t);
    assert_eq!(rows(&mut s, "SELECT row(3) = ALL(ARRAY[row(1), row(2::int8)])"), f);
    // An opaque record is checked against the known shape only up to the deciding column.
    execute(
        &mut s,
        "CREATE FUNCTION opaque(v int8) RETURNS record LANGUAGE plpgsql AS \
         $$ BEGIN RETURN row('a'::char(2), v); END $$",
    );
    let sql = "SELECT row('a'::char(1), 1) = opaque(1)";
    assert_eq!(s.simple_query(sql).expect_err(sql).sqlstate.code(), "42804");
    assert_eq!(rows(&mut s, "SELECT row('b'::char(1), 1) = opaque(1)"), f);
}

#[test]
fn operators_of_shared_composite_types_are_looked_up_once() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE c0 AS (a int, b int)");
    // 2^40 paths lead to the innermost columns.
    for i in 1..=40 {
        execute(&mut s, &format!("CREATE TYPE c{i} AS (a c{p}, b c{p})", p = i - 1));
    }
    let sql = "SELECT a = b FROM (SELECT row(NULL::c40) a) l, (SELECT row(NULL::c40) b) r";
    assert_eq!(rows(&mut s, sql), vec![vec![Datum::Bool(true)]]);
    // Orderability is settled from the types alone, before any row is read.
    let sql = "SELECT count(*) FROM (SELECT row(NULL::c40) r WHERE false) s GROUP BY r";
    assert!(rows(&mut s, sql).is_empty());
    execute(&mut s, "CREATE TABLE c0_rows(x int)");
    let sql = "SELECT row(NULL::c40) r FROM c0_rows ORDER BY r";
    assert!(rows(&mut s, sql).is_empty());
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
