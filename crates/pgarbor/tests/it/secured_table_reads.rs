//! A table with row security reads like the table it is, and its policies may read views but not the table itself.

use crate::support;

use pgarbor::Database;
use support::{execute, seen, session};

#[test]
fn secured_tables_keep_their_columns_and_policies_may_not_recurse() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE ROLE u",
        "CREATE TABLE t(a int PRIMARY KEY, b int, d int, vg int GENERATED ALWAYS AS (a * 3) VIRTUAL)",
        "ALTER TABLE t DROP COLUMN d",
        "INSERT INTO t VALUES (1, 1), (2, 2), (3, 3)",
        "CREATE TABLE s(a int)",
        "INSERT INTO s VALUES (2), (3)",
        "CREATE VIEW v AS SELECT a FROM s",
        "CREATE TABLE p(a int, b int) PARTITION BY RANGE (a)",
        "CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (10)",
        "INSERT INTO p VALUES (1, 1), (2, 2)",
        "GRANT SELECT, UPDATE ON t, s, p, v TO u",
        "CREATE POLICY y ON t FOR SELECT USING (a IN (SELECT a FROM v))",
        "CREATE POLICY y ON p USING (a > 1)",
        "ALTER TABLE t ENABLE ROW LEVEL SECURITY",
        "ALTER TABLE p ENABLE ROW LEVEL SECURITY",
        "SET ROLE u",
    ] {
        execute(&mut s, sql);
    }
    for (sql, expected) in [
        ("SELECT public.t.a FROM public.t ORDER BY 1", "2; 3"),
        ("SELECT * FROM t ORDER BY a", "2|2|6; 3|3|9"),
        ("SELECT t::text FROM t ORDER BY a", "(2,2,6); (3,3,9)"),
        ("SELECT row_to_json(t)::text FROM t WHERE vg > 6", "{\"a\":3,\"b\":3,\"vg\":9}"),
        ("SELECT ctid::text, tableoid::regclass::text, a FROM t ORDER BY a", "(0,2)|t|2; (0,3)|t|3"),
        ("SELECT tableoid::regclass::text, a FROM p", "p1|2"),
        ("SELECT a, b, count(*) FROM t GROUP BY a ORDER BY a", "2|2|1; 3|3|1"),
        ("SELECT row_security_active('t'), row_security_active('s')", "t|f"),
        ("RESET ROLE", ""),
        ("SELECT row_security_active('t')", "f"),
        ("CREATE POLICY w ON t FOR UPDATE USING (a IN (SELECT a FROM t))", ""),
        ("SET ROLE u", ""),
        ("UPDATE t SET b = 7 WHERE a = 2", "42P17 infinite recursion detected in policy for relation \"t\""),
        ("RESET ROLE", ""),
        ("DROP POLICY y ON t", ""),
        ("CREATE POLICY y ON t FOR SELECT USING (a > 1)", ""),
        ("SET ROLE u", ""),
        ("UPDATE t SET b = 7 WHERE a = 2 RETURNING a, b", "2|7"),
        ("RESET ROLE", ""),
        ("CREATE POLICY y ON s USING (EXISTS (SELECT FROM t WHERE t.a = s.a))", ""),
        ("ALTER TABLE s ENABLE ROW LEVEL SECURITY", ""),
        ("SET ROLE u", ""),
        ("SELECT a FROM s ORDER BY a", "2; 3"),
        ("RESET ROLE", ""),
        ("ALTER POLICY y ON t USING (EXISTS (SELECT FROM s WHERE s.a = t.a))", ""),
        ("SET ROLE u", ""),
        ("SELECT a FROM s", "42P17 infinite recursion detected in policy for relation \"s\""),
        ("SELECT a FROM t", "42P17 infinite recursion detected in policy for relation \"t\""),
    ] {
        assert_eq!(seen(&mut s, sql), expected, "{sql}");
    }
}
