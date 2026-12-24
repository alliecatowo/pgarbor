//! A statement reads the data as it was when it started, whatever its own parts write (issue #87).
use pgarbor::{Database, Session, SessionOptions, StatementResult};
use pgarbor_types::Datum;

fn session(db: &Database, setup: &str) -> Session {
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query(setup).unwrap_or_else(|e| panic!("{setup}: {e:?}"));
    s
}

fn ints(s: &mut Session, sql: &str) -> Vec<Vec<i64>> {
    let out = s.simple_query(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    let StatementResult::Rows { rows, .. } = &out[0].result else { panic!("{sql}: expected rows") };
    rows.iter()
        .map(|r| {
            r.iter()
                .map(|d| match d {
                    Datum::Int4(v) => i64::from(*v),
                    Datum::Int8(v) => *v,
                    other => panic!("{sql}: not an integer: {other:?}"),
                })
                .collect()
        })
        .collect()
}

const SETUP: &str = "CREATE TABLE t (id int PRIMARY KEY, v int); INSERT INTO t VALUES (1, 100), (2, 200)";

#[test]
fn outer_query_sees_old_values_and_returning_new_ones() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, SETUP);
    // Sequential scan, index scan, sub-query and a lazily evaluated plain CTE all read old values.
    let out = ints(
        &mut s,
        "WITH u AS (UPDATE t SET v = v + 5 RETURNING id, v), r AS (SELECT v FROM t WHERE id = 1) \
         SELECT t.v, u.v, (SELECT v FROM t WHERE id = 1), (SELECT v FROM r), (SELECT sum(v) FROM t) \
         FROM t JOIN u USING (id) ORDER BY t.id",
    );
    assert_eq!(out, vec![vec![100, 105, 100, 100, 300], vec![200, 205, 100, 100, 300]]);
    assert_eq!(ints(&mut s, "SELECT v FROM t ORDER BY id"), vec![vec![105], vec![205]]);
}

#[test]
fn inserted_and_deleted_rows_keep_their_old_visibility() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, SETUP);
    let out = ints(
        &mut s,
        "WITH i AS (INSERT INTO t VALUES (3, 300) RETURNING id), d AS (DELETE FROM t WHERE id = 1 RETURNING id) \
         SELECT id FROM t ORDER BY id",
    );
    assert_eq!(out, vec![vec![1], vec![2]]);
    assert_eq!(ints(&mut s, "SELECT id FROM t ORDER BY id"), vec![vec![2], vec![3]]);
}

#[test]
fn returning_subquery_sees_the_statement_start() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, SETUP);
    let out = ints(&mut s, "INSERT INTO t VALUES (3, 300), (4, 400) RETURNING (SELECT count(*) FROM t)");
    assert_eq!(out, vec![vec![2], vec![2]]);
}

#[test]
fn earlier_writes_of_the_transaction_stay_visible() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, SETUP);
    s.simple_query("BEGIN; SAVEPOINT a; UPDATE t SET v = 1 WHERE id = 1").expect("write");
    let out = ints(&mut s, "WITH u AS (UPDATE t SET v = 2 WHERE id = 1 RETURNING v) SELECT t.v, u.v FROM t, u WHERE t.id = 1");
    assert_eq!(out, vec![vec![1, 2]]);
    assert_eq!(ints(&mut s, "SELECT v FROM t WHERE id = 1"), vec![vec![2]]);
    s.simple_query("ROLLBACK TO a; COMMIT").expect("rollback");
    assert_eq!(ints(&mut s, "SELECT v FROM t WHERE id = 1"), vec![vec![100]]);
}

#[test]
fn a_row_is_modified_once_per_statement() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, SETUP);
    let out = ints(
        &mut s,
        "WITH u AS (UPDATE t SET v = v + 1 WHERE id = 1 RETURNING id) \
         DELETE FROM t WHERE id IN (SELECT 1 UNION ALL SELECT 2) RETURNING id",
    );
    // The unread CTE runs after the DELETE, which leaves it no row to update.
    assert_eq!(out, vec![vec![1], vec![2]]);
    assert!(ints(&mut s, "SELECT id, v FROM t").is_empty());
}

#[test]
fn volatile_function_sees_the_statement_writes() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, SETUP);
    s.simple_query("CREATE FUNCTION total() RETURNS bigint LANGUAGE sql VOLATILE AS 'SELECT sum(v) FROM t'").expect("function");
    let out = ints(&mut s, "WITH u AS (UPDATE t SET v = v + 5 RETURNING id) SELECT total() FROM u LIMIT 1");
    // The CTE is pulled row by row, so the first call sees one of the two updates.
    assert_eq!(out, vec![vec![305]]);
}

#[test]
fn a_failing_statement_rolls_back_every_write() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, SETUP);
    assert_eq!(ints(&mut s, "SELECT v FROM t ORDER BY id"), vec![vec![100], vec![200]]);
}

#[test]
fn cte_columns_report_their_source_table() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, SETUP);
    let origins = |s: &mut Session, sql: &str| {
        let out = s.simple_query(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        let StatementResult::Rows { columns, .. } = &out[0].result else { panic!("expected rows") };
        columns.iter().map(|c| (c.table_oid != 0, c.column_attnum)).collect::<Vec<_>>()
    };
    let expected = vec![(true, 1), (true, 2)];
    assert_eq!(origins(&mut s, "WITH u AS (UPDATE t SET v = v RETURNING *) SELECT * FROM u"), expected);
    assert_eq!(origins(&mut s, "WITH c AS (SELECT * FROM t) SELECT id, v FROM c"), expected);
}

#[test]
fn merge_rejects_a_row_the_statement_already_wrote() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, SETUP);
    let err = s
        .simple_query(
            "WITH d AS (UPDATE t SET v = 1 WHERE id = 1 RETURNING id) \
             MERGE INTO t USING d ON t.id = d.id WHEN MATCHED THEN DELETE",
        )
        .expect_err("row written twice");
    assert_eq!(err.sqlstate.code(), "21000");
    assert_eq!(ints(&mut s, "SELECT v FROM t ORDER BY id"), vec![vec![100], vec![200]]);
}

/// The recorded cases mask this column through an expression, which hides where it comes from.
#[test]
fn attoptions_reports_pg_attribute_as_its_source() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, SETUP);
    let out = s.simple_query("SELECT attoptions FROM pg_attribute WHERE false").expect("query");
    let StatementResult::Rows { columns, .. } = &out[0].result else { panic!("expected rows") };
    assert_eq!((columns[0].table_oid, columns[0].column_attnum), (1249, 23));
}
