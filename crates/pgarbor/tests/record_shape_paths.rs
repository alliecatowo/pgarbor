//! Anonymous record shapes across recursive CTEs, hashed `IN` and unknown `ROW` fields. Expected
//! values and SQLSTATEs were taken from PostgreSQL 18.
mod support;
use pgarbor::Database;
use pgarbor_types::Datum;
use support::{rows, session};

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
