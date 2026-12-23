//! The `ctid` system column and the `tid` type in the statements that locate rows by it. Expected
//! values were taken from PostgreSQL 18.
use crate::support;
use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn text(s: &mut Session, sql: &str) -> String {
    match &rows(s, sql)[0][0] {
        Datum::Text(t) => t.clone(),
        Datum::Null => "NULL".to_string(),
        other => panic!("expected text from {sql}: {other:?}"),
    }
}

fn ids(s: &mut Session) -> String {
    text(s, "SELECT string_agg(id::text, ',' ORDER BY id) FROM t")
}

fn table(s: &mut Session) {
    execute(s, "CREATE TABLE t (id int, v text)");
    execute(s, "INSERT INTO t VALUES (1, 'a'), (2, 'b'), (3, 'a'), (4, 'c')");
}

#[test]
fn ctid_is_readable_in_queries() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    table(&mut s);
    for (sql, want) in [
        ("SELECT string_agg(ctid::text, ' ' ORDER BY id) FROM t", "(0,1) (0,2) (0,3) (0,4)"),
        ("SELECT id::text FROM t WHERE ctid = '(0,2)'", "2"),
        ("SELECT (min(ctid), max(ctid))::text FROM t", "(\"(0,1)\",\"(0,4)\")"),
        ("SELECT string_agg(id::text, ',' ORDER BY ctid DESC) FROM t WHERE ctid > '(0,1)'", "4,3,2"),
        ("SELECT ctid::text || ' ' || tableoid::regclass::text FROM t WHERE id = 3", "(0,3) t"),
        ("SELECT (SELECT u.id FROM t u WHERE u.ctid = t.ctid)::text FROM t WHERE id = 4", "4"),
        ("SELECT b.ctid::text FROM t a LEFT JOIN t b ON b.id = a.id + 10 WHERE a.id = 1", "NULL"),
        ("SELECT count(*)::text FROM t a JOIN t b ON a.ctid = b.ctid", "4"),
        ("SELECT (t.*)::text FROM t WHERE ctid = '(0,4)'", "(4,c)"),
        ("SELECT ctid::text FROM t WHERE id = 2 FOR UPDATE", "(0,2)"),
    ] {
        assert_eq!(text(&mut s, sql), want, "{sql}");
    }
    // The column does not widen `*`.
    assert_eq!(rows(&mut s, "SELECT * FROM t WHERE ctid = '(0,1)'")[0].len(), 2);
}

#[test]
fn dml_locates_rows_by_ctid() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    table(&mut s);
    execute(&mut s, "DELETE FROM t a USING t b WHERE a.v = b.v AND a.ctid > b.ctid");
    assert_eq!(ids(&mut s), "1,2,4");
    execute(&mut s, "DELETE FROM t WHERE ctid IN (SELECT ctid FROM t ORDER BY id DESC LIMIT 1)");
    assert_eq!(ids(&mut s), "1,2");
    execute(
        &mut s,
        "WITH batch AS (SELECT ctid FROM t ORDER BY id FOR UPDATE LIMIT 1) \
         UPDATE t SET id = 10 FROM batch WHERE t.ctid = batch.ctid",
    );
    assert_eq!(ids(&mut s), "2,10");
}

#[test]
fn merge_reads_the_ctid_of_a_source_table() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE tt (a int)");
    execute(&mut s, "INSERT INTO tt VALUES (1)");
    execute(&mut s, "CREATE TABLE src (a int)");
    execute(&mut s, "INSERT INTO src VALUES (1), (2)");
    let merged = "MERGE INTO tt USING src s ON s.ctid = '(0,1)' AND tt.a = s.a \
                  WHEN MATCHED THEN UPDATE SET a = 10 RETURNING tt.a";
    assert_eq!(rows(&mut s, merged), vec![vec![Datum::Int4(10)]]);
    let updated = "MERGE INTO tt USING src s ON tt.a = s.a + 9 \
                   WHEN MATCHED THEN UPDATE SET a = length(s.ctid::text) RETURNING tt.a";
    assert_eq!(rows(&mut s, updated), vec![vec![Datum::Int4(5)]]);
    let inserted = "MERGE INTO tt USING src s ON s.ctid = '(0,2)' AND tt.a = s.a + 40 \
                    WHEN NOT MATCHED AND s.a = 2 THEN INSERT VALUES (length(s.ctid::text)) \
                    RETURNING s.ctid::text || ' ' || tt.a::text";
    assert_eq!(text(&mut s, inserted), "(0,2) 5");
}

#[test]
fn merge_when_conditions_read_a_source_ctid_only_through_a_sub_select() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE tt (a int)");
    execute(&mut s, "INSERT INTO tt VALUES (1), (2)");
    execute(&mut s, "CREATE TABLE src (a int)");
    execute(&mut s, "INSERT INTO src VALUES (1), (2), (3), (4)");
    for reference in ["s.ctid", "tt.ctid"] {
        let direct = format!("MERGE INTO tt USING src s ON tt.a = s.a WHEN MATCHED AND {reference} = '(0,1)' THEN DELETE");
        let error = s.simple_query(&direct).unwrap_err();
        assert_eq!(error.sqlstate.code(), "42P10", "{direct}: {error:?}");
        assert_eq!(error.message, "cannot use system column \"ctid\" in MERGE WHEN condition");
    }
    let merged = "MERGE INTO tt USING src s ON tt.a = s.a \
                  WHEN MATCHED AND (SELECT s.ctid) = '(0,1)'::tid THEN DELETE \
                  WHEN NOT MATCHED AND (SELECT s.ctid) = '(0,4)'::tid THEN INSERT VALUES (s.a)";
    execute(&mut s, merged);
    assert_eq!(text(&mut s, "SELECT string_agg(a::text, ',' ORDER BY a) FROM tt"), "2,4");
}
