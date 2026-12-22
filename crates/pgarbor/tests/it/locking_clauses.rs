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

#[test]
fn a_locking_clause_is_refused_where_rows_do_not_come_from_one_table_row() {
    let setup = "CREATE TABLE p(id int primary key, v int); CREATE TABLE c(id int primary key, p_id int); \
                 INSERT INTO p VALUES (1,1),(2,2); INSERT INTO c VALUES (1,1); \
                 CREATE VIEW total AS SELECT count(*) FROM p; CREATE VIEW locked AS SELECT * FROM total FOR UPDATE";
    let nullable = "0A000 FOR UPDATE cannot be applied to the nullable side of an outer join";
    check(setup, &[
        ("SELECT * FROM p LEFT JOIN c ON c.p_id = p.id FOR UPDATE", nullable),
        ("SELECT * FROM c RIGHT JOIN p ON c.p_id = p.id FOR UPDATE OF c", nullable),
        ("SELECT * FROM c FULL JOIN p ON c.p_id = p.id FOR UPDATE OF p", nullable),
        ("SELECT p.id FROM p LEFT JOIN (SELECT p_id FROM c) s ON s.p_id = p.id FOR UPDATE", nullable),
        ("SELECT p.id FROM p LEFT JOIN c ON c.p_id = p.id ORDER BY 1 FOR UPDATE OF p", "1; 2"),
        // WHERE, or the condition of a join above, makes the outer join an inner one.
        ("SELECT p.id FROM p LEFT JOIN c ON c.p_id = p.id WHERE c.id = 1 FOR UPDATE", "1"),
        ("SELECT q.id FROM p q JOIN (p LEFT JOIN c ON c.p_id = p.id) ON c.id = q.id FOR UPDATE", "1"),
        // Nothing to lock on the nullable side.
        ("SELECT p.id FROM p LEFT JOIN (SELECT 1 AS p_id) s ON s.p_id = p.id ORDER BY 1 FOR UPDATE", "1; 2"),
        ("SELECT * FROM (SELECT count(*) FROM p) s FOR UPDATE", "0A000 FOR UPDATE is not allowed with aggregate functions"),
        ("SELECT * FROM (SELECT DISTINCT v FROM p) s FOR SHARE", "0A000 FOR SHARE is not allowed with DISTINCT clause"),
        ("SELECT * FROM (SELECT v FROM p UNION SELECT 1) s FOR UPDATE", "0A000 FOR UPDATE is not allowed with UNION/INTERSECT/EXCEPT"),
        ("SELECT * FROM total FOR UPDATE", "0A000 FOR UPDATE is not allowed with aggregate functions"),
        ("SELECT * FROM locked", "0A000 FOR UPDATE is not allowed with aggregate functions"),
        ("SELECT * FROM generate_series(1, 2) g FOR UPDATE OF g", "0A000 FOR UPDATE cannot be applied to a function"),
        ("SELECT * FROM (p JOIN c ON c.p_id = p.id) j FOR UPDATE OF j", "0A000 FOR UPDATE cannot be applied to a join"),
    ]);
}

#[test]
fn a_locking_clause_locks_the_rows_a_view_or_sub_select_reads() {
    let db = Database::in_memory().expect("database");
    let (mut one, mut two) = (session(&db, "main"), session(&db, "main"));
    one.simple_query(
        "CREATE TABLE t(id int primary key, v int); CREATE TABLE u(id int primary key, v int); \
         INSERT INTO t VALUES (1,1),(2,2),(3,3); INSERT INTO u VALUES (1,1),(2,2),(3,3); \
         CREATE VIEW simple AS SELECT id, v + 1 AS w FROM t WHERE v < 100; \
         CREATE VIEW joined AS SELECT t.id, u.v FROM t JOIN u ON u.id = t.id; \
         CREATE VIEW barrier WITH (security_barrier) AS SELECT * FROM t WHERE v < 100; \
         CREATE VIEW locking AS SELECT * FROM t FOR UPDATE",
    )
    .expect("setup");
    let free = |table: &str| format!("SELECT id FROM {table} ORDER BY id FOR UPDATE SKIP LOCKED");
    for (sql, free_in_t, free_in_u) in [
        ("SELECT * FROM simple WHERE id = 1 FOR UPDATE", "2; 3", "1; 2; 3"),
        ("SELECT * FROM (SELECT * FROM t) s WHERE id = 1 FOR UPDATE OF s", "2; 3", "1; 2; 3"),
        ("SELECT * FROM joined WHERE id = 1 FOR UPDATE OF joined", "2; 3", "2; 3"),
        ("SELECT * FROM (SELECT * FROM t ORDER BY id LIMIT 1) s FOR UPDATE OF s", "2; 3", "1; 2; 3"),
        ("SELECT * FROM (SELECT * FROM t ORDER BY id) s WHERE id = 2 FOR UPDATE", "1; 3", "1; 2; 3"),
        ("SELECT * FROM barrier WHERE id = 2 FOR UPDATE", "1; 3", "1; 2; 3"),
        ("SELECT * FROM locking WHERE id = 2", "1; 3", "1; 2; 3"),
        ("SELECT s.w FROM u LEFT JOIN simple s ON s.id = u.id AND s.w > 1 WHERE s.w = 3 FOR SHARE", "1; 3", "1; 3"),
        ("SELECT s FROM (SELECT * FROM t WHERE id = 3) s FOR UPDATE", "1; 2", "1; 2; 3"),
        ("SELECT s.* FROM u, LATERAL (SELECT u.v + t.v FROM t WHERE t.id = u.id) s WHERE u.id = 2 FOR UPDATE OF s", "1; 3", "1; 2; 3"),
    ] {
        one.simple_query("BEGIN").expect("begin");
        one.simple_query(sql).expect(sql);
        assert_eq!(seen(&mut two, &free("t")), free_in_t, "{sql}");
        assert_eq!(seen(&mut two, &free("u")), free_in_u, "{sql}");
        one.simple_query("ROLLBACK").expect("rollback");
    }
}
