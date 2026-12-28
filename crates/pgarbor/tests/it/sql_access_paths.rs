//! Privileges, row-level security and the scope of stored text on the ways a statement can reach a table:
//! ON CONFLICT and MERGE through views, rules, triggers, row locks, inlined functions, prepared statements,
//! and plans that look rows up or drop a part of the query. The expected results are those of PostgreSQL 18.6.

use crate::support;

use std::sync::{Arc, Mutex};

use pgarbor::{CopyChannel, CopyDirection, Database, Session};
use pgarbor_common::Result;
use support::{execute, seen, session};

/// A session of the bootstrap superuser, with roles `u` (the caller) and `w` (the owner of views).
fn with_roles() -> Session {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    run(&mut s, &["CREATE ROLE u", "CREATE ROLE w", "GRANT ALL ON SCHEMA public TO u, w"]);
    s
}

fn run(s: &mut Session, script: &[&str]) {
    for sql in script {
        execute(s, sql);
    }
}

fn check(s: &mut Session, cases: &[(&str, &str)]) {
    for (sql, expected) in cases {
        assert_eq!(seen(s, sql), *expected, "{sql}");
    }
}

/// Each statement fails with this DETAIL.
fn details(s: &mut Session, cases: &[(&str, Option<&str>)]) {
    for (sql, detail) in cases {
        let e = s.simple_query(sql).expect_err(sql);
        assert_eq!(e.detail.as_deref(), *detail, "{sql}: {}", e.message);
    }
}

#[test]
fn an_upsert_through_a_view_needs_every_privilege_on_each_level() {
    let mut s = with_roles();
    run(&mut s, &[
        "CREATE TABLE b(id int PRIMARY KEY, v int, s text DEFAULT 'secret')",
        "INSERT INTO b VALUES (1, 1), (2, 2)",
        "CREATE VIEW v AS SELECT id, v FROM b",
        "CREATE VIEW n AS SELECT id, v FROM v",
        "ALTER VIEW v OWNER TO w",
        "ALTER VIEW n OWNER TO w",
        "GRANT SELECT, INSERT, UPDATE ON b TO w",
        "GRANT INSERT ON v TO u",
        "SET ROLE u",
    ]);
    check(&mut s, &[
        ("INSERT INTO v VALUES (1, 9) ON CONFLICT DO NOTHING", ""),
        ("INSERT INTO v VALUES (1, 9) ON CONFLICT (id) DO NOTHING", "42501 permission denied for view v"),
    ]);
    run(&mut s, &[
        "RESET ROLE",
        "GRANT SELECT (id) ON v TO u",
        "SET ROLE u",
    ]);
    check(&mut s, &[
        ("INSERT INTO v VALUES (1, 9) ON CONFLICT (id) DO NOTHING", ""),
        ("INSERT INTO v VALUES (1, 9) ON CONFLICT (id) DO UPDATE SET v = 9", "42501 permission denied for view v"),
    ]);
    run(&mut s, &[
        "RESET ROLE",
        "GRANT UPDATE (v) ON v TO u",
        "SET ROLE u",
    ]);
    check(&mut s, &[
        ("INSERT INTO v VALUES (1, 9) ON CONFLICT (id) DO UPDATE SET v = 9 RETURNING id", "1"),
        ("INSERT INTO v VALUES (1, 8) ON CONFLICT (id) DO UPDATE SET v = excluded.id", ""),
        ("INSERT INTO v VALUES (1, 8) ON CONFLICT (id) DO UPDATE SET v = excluded.v", "42501 permission denied for view v"),
        ("INSERT INTO v VALUES (1, 8) ON CONFLICT (id) DO UPDATE SET v = v.v + 1", "42501 permission denied for view v"),
        ("INSERT INTO v VALUES (1, 8) ON CONFLICT (id) DO UPDATE SET v = 7 WHERE v.v = 1", "42501 permission denied for view v"),
        ("INSERT INTO v VALUES (1, 8) ON CONFLICT (id) DO UPDATE SET id = 7", "42501 permission denied for view v"),
        ("INSERT INTO v VALUES (1, 8) ON CONFLICT (id) DO UPDATE SET v = 7 RETURNING old.v", "42501 permission denied for view v"),
    ]);
    run(&mut s, &[
        "RESET ROLE",
        "GRANT ALL ON n TO u",
        "REVOKE UPDATE ON b FROM w",
        "SET ROLE u",
    ]);
    check(&mut s, &[
        ("INSERT INTO n VALUES (1, 8) ON CONFLICT (id) DO UPDATE SET v = 6", "42501 permission denied for table b"),
        ("INSERT INTO n VALUES (1, 8) ON CONFLICT (id) DO NOTHING", ""),
    ]);
    run(&mut s, &[
        "RESET ROLE",
        "GRANT UPDATE (v) ON b TO w",
        "REVOKE SELECT ON b FROM w",
        "SET ROLE u",
    ]);
    check(&mut s, &[
        ("INSERT INTO n VALUES (1, 8) ON CONFLICT (id) DO UPDATE SET v = 6", "42501 permission denied for table b"),
        ("INSERT INTO n VALUES (1, 8) ON CONFLICT DO NOTHING", ""),
    ]);
    run(&mut s, &[
        "RESET ROLE",
        "GRANT SELECT (id, v) ON b TO w",
        "SET ROLE u",
    ]);
    check(&mut s, &[
        ("INSERT INTO n VALUES (1, 8) ON CONFLICT (id) DO UPDATE SET v = excluded.v + n.v RETURNING *", "1|9"),
    ]);
}

#[test]
fn a_merge_into_a_view_needs_each_action_and_what_it_reads() {
    let mut s = with_roles();
    run(&mut s, &[
        "CREATE TABLE b(id int PRIMARY KEY, v int)",
        "INSERT INTO b VALUES (1, 1), (2, 2)",
        "CREATE VIEW v AS SELECT id, v FROM b",
        "CREATE VIEW i WITH (security_invoker) AS SELECT id, v FROM b",
        "ALTER VIEW v OWNER TO w",
        "GRANT ALL ON b TO w",
        "GRANT UPDATE (v) ON v TO u",
        "SET ROLE u",
    ]);
    check(&mut s, &[
        ("MERGE INTO v USING (VALUES (1)) k(k) ON true WHEN MATCHED THEN UPDATE SET v = 1", ""),
        ("MERGE INTO v USING (VALUES (1)) k(k) ON id = k WHEN MATCHED THEN UPDATE SET v = 1", "42501 permission denied for view v"),
    ]);
    run(&mut s, &[
        "RESET ROLE",
        "GRANT SELECT (id) ON v TO u",
        "GRANT SELECT ON i TO u",
        "SET ROLE u",
    ]);
    check(&mut s, &[
        ("MERGE INTO v USING (VALUES (1)) k(k) ON id = k WHEN MATCHED THEN UPDATE SET v = 3 RETURNING id", "1"),
        ("MERGE INTO v USING (VALUES (1)) k(k) ON id = k WHEN MATCHED AND v = 3 THEN UPDATE SET v = 1", "42501 permission denied for view v"),
        ("MERGE INTO v USING (VALUES (1)) k(k) ON id = k WHEN MATCHED THEN UPDATE SET v = 1 RETURNING v.v", "42501 permission denied for view v"),
        ("MERGE INTO v USING (VALUES (1)) k(k) ON id = k WHEN MATCHED THEN DELETE", "42501 permission denied for view v"),
        ("MERGE INTO v USING (VALUES (9)) k(k) ON id = k WHEN NOT MATCHED THEN INSERT VALUES (9, 9)", "42501 permission denied for view v"),
        ("MERGE INTO i USING (VALUES (1)) k(k) ON id = k WHEN MATCHED THEN DO NOTHING", "42501 permission denied for table b"),
    ]);
}

#[test]
fn row_security_below_a_view_is_that_of_its_owner() {
    let mut s = with_roles();
    run(&mut s, &[
        "CREATE TABLE t(id int PRIMARY KEY, v int)",
        "INSERT INTO t VALUES (1, 1), (2, 2), (3, 3)",
        "CREATE VIEW v AS SELECT id, v FROM t",
        "ALTER VIEW v OWNER TO w",
        "ALTER TABLE t ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY a ON t FOR SELECT TO u USING (id = 1)",
        "CREATE POLICY b ON t FOR SELECT TO w USING (id < 3)",
        "CREATE POLICY c ON t FOR UPDATE TO w USING (id = 2) WITH CHECK (v < 10)",
        "CREATE POLICY d ON t FOR DELETE TO w USING (id = 3)",
        "CREATE POLICY e ON t FOR INSERT TO w WITH CHECK (v < 10)",
        "GRANT ALL ON t TO w",
        "GRANT ALL ON v TO u",
        "GRANT SELECT ON t TO u",
        "SET ROLE u",
    ]);
    check(&mut s, &[
        ("SELECT id FROM t", "1"),
        ("SELECT id FROM v ORDER BY id", "1; 2"),
        ("SELECT id FROM v FOR UPDATE", "2"),
        ("UPDATE v SET v = v + 1 RETURNING id, v", "2|3"),
        ("UPDATE v SET v = 11", "42501 new row violates row-level security policy for table \"t\""),
        ("DELETE FROM v RETURNING id", ""),
        ("INSERT INTO v VALUES (4, 11)", "42501 new row violates row-level security policy for table \"t\""),
        ("INSERT INTO v VALUES (4, 4)", ""),
        ("INSERT INTO v VALUES (5, 5) RETURNING id", "42501 new row violates row-level security policy for table \"t\""),
        ("INSERT INTO v VALUES (2, 5) ON CONFLICT (id) DO UPDATE SET v = 7 RETURNING id, v", "2|7"),
        ("INSERT INTO v VALUES (2, 5) ON CONFLICT (id) DO UPDATE SET v = 77", "42501 new row violates row-level security policy for table \"t\""),
        ("INSERT INTO v VALUES (1, 5) ON CONFLICT (id) DO UPDATE SET v = 7", "42501 new row violates row-level security policy (USING expression) for table \"t\""),
        ("MERGE INTO v USING (VALUES (2)) k(k) ON id = k WHEN MATCHED THEN UPDATE SET v = 8 RETURNING id, v.v", "2|8"),
        ("MERGE INTO v USING (VALUES (2)) k(k) ON id = k WHEN MATCHED THEN UPDATE SET v = 88", "42501 new row violates row-level security policy for table \"t\""),
        ("MERGE INTO v USING (VALUES (1), (2)) k(k) ON id = k WHEN MATCHED THEN DELETE", "42501 target row violates row-level security policy (USING expression) for table \"t\""),
        ("MERGE INTO v USING (VALUES (9)) k(k) ON id = k WHEN NOT MATCHED THEN INSERT VALUES (9, 99)", "42501 new row violates row-level security policy for table \"t\""),
    ]);
}

#[test]
fn a_row_lock_takes_update_on_the_view_and_below_it() {
    let mut s = with_roles();
    run(&mut s, &[
        "CREATE TABLE t(id int, v int)",
        "INSERT INTO t VALUES (1, 1)",
        "CREATE VIEW v AS SELECT id, v FROM t",
        "CREATE VIEW l AS SELECT id, v FROM t FOR UPDATE",
        "ALTER VIEW v OWNER TO w",
        "ALTER VIEW l OWNER TO w",
        "GRANT SELECT ON t TO w",
        "GRANT SELECT ON v, l TO u",
        "SET ROLE u",
    ]);
    check(&mut s, &[
        ("SELECT id FROM v FOR UPDATE", "42501 permission denied for view v"),
        ("SELECT id FROM (SELECT * FROM v) q FOR SHARE", "42501 permission denied for view v"),
        ("SELECT id FROM v WHERE false FOR UPDATE", "42501 permission denied for view v"),
        ("SELECT id FROM l", "42501 permission denied for table t"),
    ]);
    run(&mut s, &[
        "RESET ROLE",
        "GRANT UPDATE (v) ON v TO u",
        "SET ROLE u",
    ]);
    check(&mut s, &[
        ("SELECT id FROM v FOR UPDATE", "42501 permission denied for table t"),
    ]);
    run(&mut s, &[
        "RESET ROLE",
        "GRANT UPDATE (id) ON t TO w",
        "SET ROLE u",
    ]);
    check(&mut s, &[
        ("SELECT id FROM v FOR KEY SHARE", "1"),
        ("SELECT id FROM l", "1"),
    ]);
}

#[test]
fn rules_and_triggers_of_a_view_keep_the_checks_of_the_statement() {
    let mut s = with_roles();
    run(&mut s, &[
        "CREATE TABLE rs(a int, b int)",
        "CREATE TABLE lg(a int)",
        "INSERT INTO rs VALUES (1, 1)",
        "CREATE VIEW rv AS SELECT a, b FROM rs",
        "CREATE VIEW tv AS SELECT a, b FROM rs",
        "CREATE RULE i AS ON INSERT TO rv DO ALSO INSERT INTO lg VALUES (new.a)",
        "CREATE RULE d AS ON DELETE TO rv DO INSTEAD UPDATE rs SET b = 0 WHERE a = old.a",
        "CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN coalesce(new, old); END'",
        "CREATE TRIGGER g INSTEAD OF INSERT OR UPDATE OR DELETE ON tv FOR EACH ROW EXECUTE FUNCTION f()",
        "ALTER VIEW rv OWNER TO w",
        "ALTER VIEW tv OWNER TO w",
        "GRANT ALL ON rs, lg TO w",
        "SET ROLE u",
    ]);
    check(&mut s, &[
        ("INSERT INTO rv VALUES (7, 7)", "42501 permission denied for view rv"),
        ("DELETE FROM rv", "42501 permission denied for view rv"),
        ("INSERT INTO tv VALUES (7, 7)", "42501 permission denied for view tv"),
        ("UPDATE tv SET b = 1", "42501 permission denied for view tv"),
    ]);
    run(&mut s, &[
        "RESET ROLE",
        "GRANT INSERT, DELETE ON rv TO u",
        "GRANT INSERT, UPDATE (b), DELETE ON tv TO u",
        "SET ROLE u",
    ]);
    check(&mut s, &[
        ("INSERT INTO rv VALUES (7, 7)", ""),
        ("DELETE FROM rv WHERE b = 7", "42501 permission denied for view rv"),
        ("DELETE FROM rv", ""),
        ("WITH rs(a, b) AS (VALUES (5, 5)), lg AS (VALUES (1)) DELETE FROM rv", ""),
        ("INSERT INTO tv VALUES (7, 7)", ""),
        ("INSERT INTO tv VALUES (7, 7) RETURNING a", "42501 permission denied for view tv"),
        ("UPDATE tv SET b = 1", ""),
        ("UPDATE tv SET b = 1 WHERE a = 1", "42501 permission denied for view tv"),
        ("MERGE INTO tv USING (VALUES (1)) k(k) ON a = k WHEN MATCHED THEN DELETE", "42501 permission denied for view tv"),
    ]);
    run(&mut s, &[
        "RESET ROLE",
        "GRANT SELECT (a) ON tv TO u",
        "SET ROLE u",
    ]);
    check(&mut s, &[
        ("UPDATE tv SET b = 1 WHERE a = 1 RETURNING a", "1"),
        ("UPDATE tv SET b = 1 WHERE a = 1 RETURNING b", "42501 permission denied for view tv"),
    ]);
    run(&mut s, &[
        "RESET ROLE",
        "REVOKE ALL ON rs FROM w",
        "SET ROLE u",
    ]);
    check(&mut s, &[
        ("INSERT INTO rv VALUES (8, 8)", "42501 permission denied for table rs"),
        ("UPDATE tv SET b = 1 WHERE a = 1", "42501 permission denied for table rs"),
    ]);
    run(&mut s, &[
        "RESET ROLE",
    ]);
    check(&mut s, &[
        ("SELECT * FROM rs ORDER BY a", "1|0; 7|0"),
        ("SELECT * FROM lg ORDER BY a", "7"),
    ]);
}

#[test]
fn every_plan_checks_the_columns_a_query_names() {
    let mut s = with_roles();
    run(&mut s, &[
        "CREATE TABLE t(id int PRIMARY KEY, v int, s text)",
        "INSERT INTO t SELECT i, i, 's' || i FROM generate_series(1, 50) i",
        "CREATE INDEX ON t(v)",
        "CREATE TABLE o(id int PRIMARY KEY, v int)",
        "INSERT INTO o SELECT i, i FROM generate_series(1, 50) i",
        "CREATE TABLE r(id int PRIMARY KEY, v int)",
        "INSERT INTO r VALUES (1, 1), (2, 2)",
        "ALTER TABLE r ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY p ON r USING (v = 1)",
        "CREATE VIEW tv AS SELECT id, v FROM t",
        "CREATE TABLE p(id int, s text) PARTITION BY LIST (id)",
        "CREATE TABLE p1 PARTITION OF p FOR VALUES IN (1)",
        "GRANT SELECT (id, v) ON t TO u",
        "GRANT SELECT (id) ON r, tv, p TO u",
        "GRANT SELECT ON o TO u",
        "SET ROLE u",
    ]);
    check(&mut s, &[
        ("SELECT s FROM t WHERE false", "42501 permission denied for table t"),
        ("SELECT v FROM tv WHERE false", "42501 permission denied for view tv"),
        ("SELECT v FROM r WHERE false", "42501 permission denied for table r"),
        ("SELECT id FROM r WHERE false", ""),
        ("SELECT s FROM p WHERE id = 9", "42501 permission denied for table p"),
        ("SELECT id FROM p WHERE id = 9", ""),
        ("SELECT o.id FROM o JOIN t ON t.s = 'x' AND false", "42501 permission denied for table t"),
        ("SELECT s FROM t LIMIT 0", "42501 permission denied for table t"),
        ("SELECT count(*) FROM t WHERE v = 3 OR v = 5", "2"),
        ("SELECT count(*) FROM t WHERE v = 3 OR s = 'x'", "42501 permission denied for table t"),
    ]);
    run(&mut s, &[
        "SET enable_hashjoin = off",
        "SET enable_mergejoin = off",
        "SET enable_seqscan = off",
    ]);
    check(&mut s, &[
        ("SELECT o.v, t.v FROM o JOIN t ON t.id = o.v WHERE o.id = 4", "4|4"),
        ("SELECT o.v, t.s FROM o JOIN t ON t.id = o.v WHERE o.id = 4", "42501 permission denied for table t"),
        ("SELECT o.v, tv.v FROM o JOIN tv ON tv.id = o.v WHERE o.id = 4", "42501 permission denied for view tv"),
        ("SELECT o.v, r.id FROM o JOIN r ON r.id = o.v WHERE o.id < 4", "1|1"),
        ("SELECT o.v, r.v FROM o JOIN r ON r.id = o.v WHERE o.id < 4", "42501 permission denied for table r"),
        ("SELECT o.id FROM o LEFT JOIN t ON t.id = o.id AND t.s = 'x' WHERE o.id < 3", "42501 permission denied for table t"),
        ("SELECT o.id FROM o WHERE EXISTS (SELECT 1 FROM t WHERE t.id = o.id AND t.s = 's1')", "42501 permission denied for table t"),
        ("WITH x AS (SELECT s FROM t) SELECT 1", "1"),
        ("EXPLAIN SELECT v FROM tv", "42501 permission denied for view tv"),
        ("SELECT (t).id FROM t", "42501 permission denied for table t"),
        ("SELECT count(t) FROM t", "42501 permission denied for table t"),
    ]);
}

#[test]
fn stored_text_does_not_see_transition_tables_or_callers_of_inlined_functions() {
    let mut s = with_roles();
    run(&mut s, &[
        "CREATE TABLE allowed(id int)",
        "INSERT INTO allowed VALUES (1)",
        "CREATE TABLE t(id int PRIMARY KEY, v int)",
        "INSERT INTO t VALUES (1, 1), (2, 2), (3, 3)",
        "CREATE POLICY p ON t USING (id IN (SELECT id FROM allowed))",
        "ALTER TABLE t ENABLE ROW LEVEL SECURITY",
        "CREATE TABLE s(id int, v int)",
        "INSERT INTO s VALUES (1, 10), (2, 20)",
        "CREATE VIEW sv AS SELECT id, v FROM s WHERE id IN (SELECT id FROM allowed) WITH CHECK OPTION",
        "CREATE FUNCTION ft() RETURNS SETOF int LANGUAGE sql STABLE AS 'SELECT id FROM t'",
        "CREATE FUNCTION fs(allowed int) RETURNS bigint LANGUAGE sql STABLE AS 'SELECT count(*) FROM sv WHERE id <= allowed'",
        "CREATE TABLE trg(id int)",
        "CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN UPDATE sv SET v = v + 1; DELETE FROM sv WHERE id > 1; UPDATE t SET v = v + 1; RETURN null; END $$",
        "CREATE TRIGGER g AFTER INSERT ON trg REFERENCING NEW TABLE AS allowed FOR EACH STATEMENT EXECUTE FUNCTION f()",
        "GRANT ALL ON t, sv, trg TO u",
        "GRANT SELECT ON allowed TO u",
        "SET ROLE u",
    ]);
    check(&mut s, &[
        ("INSERT INTO trg VALUES (2), (3)", ""),
        ("WITH allowed(id) AS (VALUES (2), (3)) SELECT * FROM ft()", "1"),
        ("WITH allowed(id) AS (VALUES (2), (3)) SELECT fs(3)", "1"),
        ("WITH allowed(id) AS (VALUES (2), (3)) INSERT INTO sv VALUES (2, 2)", "44000 new row violates check option for view \"sv\""),
        ("WITH allowed(id) AS (VALUES (2), (3)) MERGE INTO sv USING allowed a ON a.id = sv.id WHEN MATCHED THEN DELETE RETURNING sv.id", ""),
        ("WITH allowed(id) AS (VALUES (2), (3)) INSERT INTO t VALUES (1, 1) ON CONFLICT (id) DO UPDATE SET v = 50 RETURNING id", "1"),
        ("WITH allowed(id) AS (VALUES (2), (3)) INSERT INTO t VALUES (2, 1) ON CONFLICT (id) DO UPDATE SET v = 50 RETURNING id", "42501 new row violates row-level security policy for table \"t\""),
    ]);
    run(&mut s, &[
        "RESET ROLE",
    ]);
    check(&mut s, &[
        ("SELECT id, v FROM t ORDER BY id", "1|50; 2|2; 3|3"),
        ("SELECT id, v FROM s ORDER BY id", "1|11; 2|20"),
    ]);
}

#[test]
fn a_prepared_statement_has_the_row_security_of_the_role_that_runs_it() {
    let mut s = with_roles();
    run(&mut s, &[
        "CREATE TABLE t(id int, v int)",
        "INSERT INTO t VALUES (1, 1), (2, 2)",
        "ALTER TABLE t ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY p ON t TO u USING (id = 1)",
        "CREATE POLICY q ON t TO w USING (id = 2)",
        "GRANT ALL ON t TO u, w",
        "CREATE FUNCTION f() RETURNS SETOF int LANGUAGE sql STABLE AS 'SELECT id FROM t'",
        "PREPARE a AS SELECT id FROM t ORDER BY id",
        "PREPARE b AS SELECT * FROM f() ORDER BY 1",
        "PREPARE c(int) AS UPDATE t SET v = $1 RETURNING id",
        "PREPARE d AS INSERT INTO t VALUES (3, 3)",
    ]);
    check(&mut s, &[
        ("EXECUTE a", "1; 2"),
        ("EXECUTE b", "1; 2"),
    ]);
    run(&mut s, &[
        "SET ROLE u",
    ]);
    check(&mut s, &[
        ("EXECUTE a", "1"),
        ("EXECUTE b", "1"),
        ("EXECUTE c(5)", "1"),
        ("EXECUTE d", "42501 new row violates row-level security policy for table \"t\""),
    ]);
    run(&mut s, &[
        "SET ROLE w",
    ]);
    check(&mut s, &[
        ("EXECUTE a", "2"),
        ("EXECUTE b", "2"),
        ("EXECUTE c(5)", "2"),
    ]);
    run(&mut s, &[
        "SET row_security = off",
    ]);
    check(&mut s, &[
        ("EXECUTE a", "42501 query would be affected by row-level security policy for table \"t\""),
    ]);
    run(&mut s, &[
        "RESET row_security",
        "RESET ROLE",
    ]);
    check(&mut s, &[
        ("EXECUTE a", "1; 2"),
        ("EXECUTE b", "1; 2"),
    ]);
}

#[test]
fn constraint_errors_hide_values_on_every_path() {
    let mut s = with_roles();
    run(&mut s, &[
        "CREATE TABLE t(id int PRIMARY KEY, s text, v int CHECK (v < 10), u int UNIQUE DEFERRABLE, r int4range, EXCLUDE USING gist (r WITH &&))",
        "INSERT INTO t VALUES (1, 's1', 1, 1, '[1,5)')",
        "CREATE TABLE p(k int, s text DEFAULT 'hidden', x int, CONSTRAINT x CHECK (x > 0)) PARTITION BY LIST (k)",
        "CREATE TABLE p1(x int, s text DEFAULT 'hidden', k int, CONSTRAINT x CHECK (x > 0))",
        "ALTER TABLE p ATTACH PARTITION p1 FOR VALUES IN (1)",
        "CREATE TABLE i(k int PRIMARY KEY, s text, CHECK (k < 5))",
        "CREATE TABLE o(k int, s text)",
        "CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO i VALUES (new.k, 'hidden'); RETURN new; END $$",
        "CREATE TRIGGER g BEFORE INSERT ON o FOR EACH ROW EXECUTE FUNCTION f()",
        "INSERT INTO i VALUES (1, 'x')",
        "CREATE VIEW iv AS SELECT k FROM i WHERE k > 0 WITH CHECK OPTION",
        "ALTER VIEW iv OWNER TO w",
        "GRANT ALL ON i TO w",
        "GRANT ALL ON iv TO u",
        "GRANT INSERT, UPDATE ON t, p, i, o TO u",
        "SET ROLE u",
    ]);
    details(&mut s, &[
        ("INSERT INTO t(id, u) VALUES (2, 1)", None),
        ("INSERT INTO t(id, r) VALUES (2, '[2,3)')", Some("Key conflicts with existing key.")),
        ("MERGE INTO t USING (VALUES (1)) k(k) ON true WHEN MATCHED THEN UPDATE SET v = 60", Some("Failing row contains (v) = (60).")),
        ("INSERT INTO p(k, x) VALUES (3, 1)", None),
        ("INSERT INTO p(k, x) VALUES (1, -1)", Some("Failing row contains (k, x) = (1, -1).")),
        ("INSERT INTO o VALUES (9, 'o')", Some("Failing row contains (k, s) = (9, hidden).")),
        ("INSERT INTO o VALUES (1, 'o')", None),
        ("INSERT INTO iv VALUES (1) ON CONFLICT (k) DO UPDATE SET k = 0", Some("Failing row contains (k) = (0).")),
        ("MERGE INTO iv USING (VALUES (1)) q(q) ON k = q WHEN MATCHED THEN UPDATE SET k = -1", Some("Failing row contains (k) = (-1).")),
    ]);
    run(&mut s, &[
        "RESET ROLE",
        "GRANT SELECT (u, r) ON t TO u",
        "GRANT SELECT (k) ON p TO u",
        "SET ROLE u",
    ]);
    details(&mut s, &[
        ("INSERT INTO t(id, u) VALUES (2, 1)", Some("Key (u)=(1) already exists.")),
        ("INSERT INTO t(id, r) VALUES (2, '[2,3)')", Some("Key (r)=([2,3)) conflicts with existing key (r)=([1,5)).")),
        ("INSERT INTO p(k, x) VALUES (3, 1)", Some("Partition key of the failing row contains (k) = (3).")),
    ]);
}

/// The client's side of COPY: what it sends, and what it got.
struct Client(Option<Vec<u8>>, Arc<Mutex<Vec<u8>>>);

impl CopyChannel for Client {
    fn start(&mut self, _direction: CopyDirection, _binary: bool, _columns: usize) -> Result<()> {
        Ok(())
    }
    fn read_chunk(&mut self) -> Result<Option<Vec<u8>>> {
        Ok(self.0.take())
    }
    fn write_chunk(&mut self, data: &[u8]) -> Result<()> {
        self.1.lock().expect("one thread").extend_from_slice(data);
        Ok(())
    }
}

#[test]
fn copy_checks_views_columns_and_policies() {
    let mut s = with_roles();
    run(&mut s, &[
        "CREATE TABLE b(id int, v int)",
        "INSERT INTO b VALUES (1, 1), (2, 2)",
        "CREATE VIEW tv AS SELECT id, v FROM b",
        "ALTER TABLE b ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY p ON b TO u USING (id = 1) WITH CHECK (id < 5)",
        "CREATE TABLE c(id int PRIMARY KEY, v int, s text DEFAULT 'hidden', CHECK (v < 10))",
        "INSERT INTO c VALUES (1, 1)",
        "GRANT SELECT (id) ON tv, b TO u",
        "GRANT INSERT ON b TO u",
        "GRANT INSERT (id, v) ON c TO u",
        "SET ROLE u",
    ]);
    for (sql, input, expected) in [
        ("COPY (SELECT v FROM tv) TO STDOUT", "", "42501 permission denied for view tv"),
        ("COPY (SELECT id FROM tv) TO STDOUT", "", "1\n2\n"),
        ("COPY b (id) TO STDOUT", "", "1\n"),
        ("COPY b (v) TO STDOUT", "", "42501 permission denied for table b"),
        ("COPY b TO STDOUT", "", "42501 permission denied for table b"),
        ("COPY (INSERT INTO c(id) VALUES (4) RETURNING id) TO STDOUT", "", "42501 permission denied for table c"),
        ("COPY b (id, v) FROM STDIN", "4\t4\n", "0A000 COPY FROM not supported with row-level security"),
        (
            "COPY c (id, v) FROM STDIN",
            "3\t11\n",
            "23514 new row for relation \"c\" violates check constraint \"c_v_check\": Failing row contains (id, v) = (3, 11).",
        ),
        ("COPY c (id, v) FROM STDIN", "1\t1\n", "23505 duplicate key value violates unique constraint \"c_pkey\""),
        ("COPY c (id, s) FROM STDIN", "1\t1\n", "42501 permission denied for table c"),
    ] {
        let output = Arc::new(Mutex::new(Vec::new()));
        s.set_copy_channel(Some(Box::new(Client(Some(input.into()), output.clone()))));
        let actual = match s.simple_query(sql) {
            Ok(_) => String::from_utf8(output.lock().expect("one thread").clone()).expect("text"),
            Err(e) => {
                let detail = e.detail.clone().map(|d| format!(": {d}")).unwrap_or_default();
                format!("{} {}{detail}", e.sqlstate.code(), e.message)
            }
        };
        assert_eq!(actual, expected, "{sql} {input:?}");
    }
}
