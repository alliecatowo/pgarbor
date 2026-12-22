//! Where a row-locking clause may stand and what it may be applied to. The expected results are
//! PostgreSQL 18.6's.
use crate::support::{seen, session};
use pgarbor::Database;

fn check(setup: &str, cases: &[(&str, &str)]) {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    s.simple_query(setup).expect("setup");
    for (sql, expected) in cases {
        assert_eq!(seen(&mut s, sql), *expected, "{sql}");
    }
}

#[test]
fn a_locking_clause_needs_no_from_and_a_limit_may_follow_it() {
    check("CREATE TABLE t(id int primary key, v int); INSERT INTO t VALUES (1,1),(2,2)", &[
        ("SELECT 1 FOR UPDATE", "1"),
        ("SELECT (SELECT v FROM t LIMIT 1) FOR SHARE", "1"),
        ("SELECT 1 AS limit FOR UPDATE LIMIT 1", "1"),
        ("SELECT 1 IS DISTINCT FROM 2 FOR NO KEY UPDATE FOR SHARE NOWAIT", "t"),
        ("SELECT * FROM (SELECT 1 FOR UPDATE) s", "1"),
        ("SELECT 1 FOR READ ONLY", "1"),
        ("SELECT id FROM t ORDER BY id FOR UPDATE SKIP LOCKED FETCH FIRST ROW ONLY", "1"),
        ("SELECT id FROM t ORDER BY id FOR UPDATE OFFSET 1 FETCH NEXT 1 ROWS ONLY", "2"),
        ("INSERT INTO t SELECT 1, 5 FOR UPDATE LIMIT 1 ON CONFLICT (id) DO UPDATE SET v = excluded.v RETURNING v", "5"),
        ("SELECT 1 FOR UPDATE OF t", "42P01 relation \"t\" in FOR UPDATE clause not found in FROM clause"),
        ("SELECT count(*) FOR UPDATE", "0A000 FOR UPDATE is not allowed with aggregate functions"),
        ("SELECT 1 UNION SELECT 2 FOR UPDATE", "0A000 FOR UPDATE is not allowed with UNION/INTERSECT/EXCEPT"),
        ("SELECT 1 FOR", "42601 syntax error at end of input"),
        ("SELECT 1 FOR UPDATE WHERE true", "42601 syntax error at or near \"WHERE\""),
        ("SELECT * FROM t FOR UPDATE LIMIT 1 FOR SHARE", "42601 syntax error at or near \"FOR\""),
    ]);
}

#[test]
fn maintenance_and_locks_are_allowed_in_a_read_only_transaction() {
    let setup = "CREATE TABLE t(id int primary key); INSERT INTO t VALUES (2),(1); \
                 BEGIN READ ONLY";
    check(setup, &[
        ("LOCK TABLE t IN SHARE MODE", ""),
        ("LOCK TABLE t", ""),
        ("REINDEX TABLE t", ""),
        ("CLUSTER t USING t_pkey", ""),
        ("ANALYZE t", ""),
        ("MERGE INTO t USING t s ON t.id = s.id WHEN MATCHED THEN DO NOTHING", ""),
        ("SELECT * FROM t", "1; 2"),
        ("MERGE INTO t USING t s ON t.id = s.id WHEN MATCHED THEN DELETE", "25006 cannot execute MERGE in a read-only transaction"),
    ]);
}
