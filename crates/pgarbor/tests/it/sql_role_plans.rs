//! Row-level security is that of the role that runs a statement, not of the one that prepared it, and a row
//! lock needs UPDATE through views and sub-selects. The expected results are those of PostgreSQL 18.6.

use crate::support;

use pgarbor::{Database, Session};
use support::{execute, seen, session};

/// A session of the bootstrap superuser with table `t` (rows 1-3), of which role `r` may only see row 1.
fn secured() -> (Database, Session) {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE ROLE r",
        "GRANT ALL ON SCHEMA public TO r",
        "CREATE TABLE u(tid int)",
        "INSERT INTO u VALUES (1)",
        "CREATE TABLE t(id int PRIMARY KEY)",
        "INSERT INTO t VALUES (1), (2), (3)",
        "CREATE POLICY p ON t USING (id IN (SELECT tid FROM u))",
        "ALTER TABLE t ENABLE ROW LEVEL SECURITY",
        "GRANT ALL ON t, u TO r",
    ] {
        execute(&mut s, sql);
    }
    (db, s)
}

fn check(s: &mut Session, cases: &[(&str, &str)]) {
    for (sql, expected) in cases {
        assert_eq!(seen(s, sql), *expected, "{sql}");
    }
}

const ALL: &str = "1; 2; 3";

#[test]
fn a_prepared_statement_follows_the_role() {
    for mode in ["auto", "force_generic_plan", "force_custom_plan"] {
        let (_db, mut s) = secured();
        execute(&mut s, &format!("SET plan_cache_mode = {mode}"));
        check(
            &mut s,
            &[
                ("PREPARE q AS SELECT id FROM t ORDER BY id", ""),
                ("PREPARE d AS DELETE FROM t RETURNING id", ""),
                ("EXECUTE q", ALL),
                ("SET ROLE r", ""),
                ("EXECUTE q", "1"),
                ("RESET ROLE", ""),
                ("EXECUTE q", ALL),
                ("SET SESSION AUTHORIZATION r", ""),
                ("EXECUTE q", "1"),
                ("EXECUTE d", "1"),
                ("RESET SESSION AUTHORIZATION", ""),
                ("EXECUTE q", "2; 3"),
            ],
        );
    }
}

#[test]
fn a_prepared_statement_follows_row_security_and_the_catalog() {
    let (_db, mut s) = secured();
    check(
        &mut s,
        &[
            ("SET plan_cache_mode = force_generic_plan", ""),
            ("PREPARE q AS SELECT id FROM t ORDER BY id", ""),
            ("SET ROLE r", ""),
            ("EXECUTE q", "1"),
            ("SET row_security = off", ""),
            ("EXECUTE q", "42501 query would be affected by row-level security policy for table \"t\""),
            ("SET row_security = on", ""),
            ("EXECUTE q", "1"),
            ("RESET ROLE", ""),
            ("CREATE ROLE g", ""),
            ("CREATE POLICY q ON t TO g USING (true)", ""),
            ("SET ROLE r", ""),
            ("EXECUTE q", "1"),
            ("RESET ROLE", ""),
            ("GRANT g TO r", ""),
            ("SET ROLE r", ""),
            ("EXECUTE q", ALL),
            ("RESET ROLE", ""),
            ("REVOKE g FROM r", ""),
            ("SET ROLE r", ""),
            ("EXECUTE q", "1"),
            ("RESET ROLE", ""),
            ("ALTER ROLE r BYPASSRLS", ""),
            ("SET ROLE r", ""),
            ("EXECUTE q", ALL),
            ("RESET ROLE", ""),
            ("ALTER ROLE r NOBYPASSRLS", ""),
            ("ALTER TABLE t DISABLE ROW LEVEL SECURITY", ""),
            ("SET ROLE r", ""),
            ("EXECUTE q", ALL),
            ("RESET ROLE", ""),
            ("ALTER TABLE t ENABLE ROW LEVEL SECURITY", ""),
            ("SET ROLE r", ""),
            ("EXECUTE q", "1"),
        ],
    );
}

#[test]
fn a_protocol_statement_follows_the_role() {
    let (_db, mut s) = secured();
    s.parse("q", "SELECT id FROM t ORDER BY id", &[]).expect("parse");
    let mut run = |s: &mut Session| {
        s.bind("", "q", &[], &[], &[]).expect("bind");
        let out = s.execute("", 0).expect("execute");
        s.sync().expect("sync");
        out.rows.len()
    };
    assert_eq!(run(&mut s), 3);
    execute(&mut s, "SET ROLE r");
    assert_eq!(run(&mut s), 1);
    execute(&mut s, "RESET ROLE");
    assert_eq!(run(&mut s), 3);
}

#[test]
fn functions_follow_the_role() {
    let (_db, mut s) = secured();
    check(
        &mut s,
        &[
            ("CREATE FUNCTION f() RETURNS SETOF int LANGUAGE sql STABLE AS 'SELECT id FROM t ORDER BY 1'", ""),
            ("CREATE FUNCTION g() RETURNS bigint LANGUAGE sql AS 'SELECT count(*) FROM t'", ""),
            ("CREATE FUNCTION p() RETURNS bigint LANGUAGE plpgsql AS 'BEGIN RETURN (SELECT count(*) FROM t); END'", ""),
            ("CREATE FUNCTION d() RETURNS bigint LANGUAGE plpgsql SECURITY DEFINER AS 'BEGIN RETURN (SELECT count(*) FROM t); END'", ""),
            ("SET plan_cache_mode = force_generic_plan", ""),
            ("PREPARE q AS SELECT * FROM f()", ""),
            ("EXECUTE q", ALL),
            ("SELECT g(), p()", "3|3"),
            ("SET ROLE r", ""),
            ("EXECUTE q", "1"),
            ("SELECT g(), p(), d()", "1|1|3"),
            ("RESET ROLE", ""),
            ("EXECUTE q", ALL),
            ("SELECT g(), p()", "3|3"),
        ],
    );
}

#[test]
fn an_inlined_table_still_needs_the_privilege_of_the_role() {
    let (_db, mut s) = secured();
    check(
        &mut s,
        &[
            ("CREATE TABLE b(id int)", ""),
            ("INSERT INTO b VALUES (1)", ""),
            ("CREATE FUNCTION h() RETURNS SETOF int LANGUAGE sql STABLE AS 'SELECT id FROM b'", ""),
            ("SET plan_cache_mode = force_generic_plan", ""),
            ("PREPARE q AS SELECT * FROM h()", ""),
            ("EXECUTE q", "1"),
            ("SET ROLE r", ""),
            ("EXECUTE q", "42501 permission denied for table b"),
        ],
    );
}

#[test]
fn a_row_lock_needs_update_through_views_and_sub_selects() {
    let (_db, mut s) = secured();
    let view = "42501 permission denied for view v";
    let table = "42501 permission denied for table b";
    check(
        &mut s,
        &[
            ("CREATE ROLE w", ""),
            ("GRANT ALL ON SCHEMA public TO w", ""),
            ("CREATE TABLE b(id int)", ""),
            ("INSERT INTO b VALUES (1)", ""),
            ("CREATE VIEW v AS SELECT id FROM b", ""),
            ("ALTER VIEW v OWNER TO w", ""),
            ("GRANT SELECT ON v TO r", ""),
            ("SET ROLE r", ""),
            ("SELECT id FROM v FOR UPDATE", view),
            ("SELECT id FROM v FOR KEY SHARE", view),
            ("SELECT * FROM (SELECT id FROM v) q FOR SHARE", view),
            ("RESET ROLE", ""),
            ("GRANT UPDATE ON v TO r", ""),
            ("SET ROLE r", ""),
            ("SELECT id FROM v FOR UPDATE", table),
            ("RESET ROLE", ""),
            ("GRANT SELECT ON b TO w", ""),
            ("SET ROLE r", ""),
            ("SELECT id FROM v FOR UPDATE", table),
            ("SELECT id FROM v WHERE false FOR UPDATE", table),
            ("SELECT id FROM v", "1"),
            ("RESET ROLE", ""),
            ("GRANT UPDATE ON b TO w", ""),
            ("SET ROLE r", ""),
            ("SELECT id FROM v FOR UPDATE", "1"),
            ("RESET ROLE", ""),
            ("GRANT SELECT ON b TO r", ""),
            ("SET ROLE r", ""),
            ("SELECT * FROM (SELECT * FROM b) q FOR UPDATE", table),
            ("SELECT * FROM b WHERE false FOR UPDATE", table),
            ("TABLE b FOR UPDATE", table),
            ("CREATE FUNCTION locks() RETURNS int LANGUAGE plpgsql AS 'BEGIN RETURN (SELECT id FROM b FOR UPDATE); END'", ""),
            ("SELECT locks()", table),
            // UPDATE on any one column is enough for a row lock.
            ("RESET ROLE", ""),
            ("GRANT UPDATE (id) ON b TO r", ""),
            ("SET ROLE r", ""),
            ("SELECT * FROM b FOR UPDATE", "1"),
            ("RESET ROLE", ""),
            ("REVOKE UPDATE (id) ON b FROM r", ""),
            ("SET ROLE r", ""),
            ("SELECT 1 WHERE EXISTS (SELECT * FROM b FOR UPDATE)", table),
            // The clause does not reach into a WITH query.
            ("WITH c AS (SELECT * FROM b) SELECT * FROM c FOR UPDATE", "1"),
        ],
    );
}

#[test]
fn a_row_lock_under_row_security_needs_update_and_its_policies() {
    let (_db, mut s) = secured();
    let table = "42501 permission denied for table s";
    check(
        &mut s,
        &[
            ("CREATE TABLE s(id int)", ""),
            ("INSERT INTO s VALUES (1), (2)", ""),
            ("ALTER TABLE s ENABLE ROW LEVEL SECURITY", ""),
            ("CREATE POLICY a ON s FOR SELECT USING (true)", ""),
            ("CREATE POLICY b ON s FOR UPDATE USING (id = 1)", ""),
            ("GRANT SELECT ON s TO r", ""),
            ("SET ROLE r", ""),
            ("SELECT * FROM s FOR UPDATE", table),
            ("SELECT * FROM s WHERE false FOR UPDATE", table),
            ("RESET ROLE", ""),
            ("GRANT UPDATE ON s TO r", ""),
            ("SET ROLE r", ""),
            ("SELECT * FROM s ORDER BY id", "1; 2"),
            ("SELECT * FROM s FOR UPDATE", "1"),
            ("SELECT * FROM (SELECT * FROM s) q FOR SHARE", "1"),
        ],
    );
}

#[test]
fn a_row_lock_adds_each_policy_once() {
    for policies in [
        &["CREATE POLICY p ON s USING (nextval('c') > 0)"][..],
        &["CREATE POLICY a ON s FOR SELECT USING (nextval('c') > 0)", "CREATE POLICY w ON s FOR UPDATE USING (nextval('c') > 0)"],
    ] {
        let (_db, mut s) = secured();
        for sql in ["CREATE TABLE s(id int)", "INSERT INTO s VALUES (1), (2)", "CREATE SEQUENCE c", "GRANT ALL ON s, c TO r"] {
            execute(&mut s, sql);
        }
        for sql in policies {
            execute(&mut s, sql);
        }
        execute(&mut s, "ALTER TABLE s ENABLE ROW LEVEL SECURITY");
        execute(&mut s, "SET ROLE r");
        for query in [
            "SELECT * FROM s FOR UPDATE",
            "SELECT * FROM (SELECT * FROM s FOR UPDATE) q FOR UPDATE",
            "SELECT * FROM (SELECT * FROM (SELECT * FROM s FOR SHARE) i) o FOR UPDATE",
        ] {
            // One call of the policy for each of the two rows.
            check(&mut s, &[("SELECT setval('c', 1, false)", "1"), (query, "1; 2"), ("SELECT nextval('c')", "3")]);
        }
    }
}

#[test]
fn a_row_lock_keeps_the_parts_of_a_policy() {
    let (_db, mut s) = secured();
    for sql in [
        "CREATE TABLE s(id int)",
        "INSERT INTO s VALUES (1)",
        "CREATE SEQUENCE c",
        "GRANT ALL ON s, c TO r",
        "CREATE POLICY a ON s FOR SELECT USING (nextval('c') < 2 AND nextval('c') < 2)",
        "CREATE POLICY w ON s FOR UPDATE USING (true)",
        "ALTER TABLE s ENABLE ROW LEVEL SECURITY",
        "SET ROLE r",
    ] {
        execute(&mut s, sql);
    }
    check(&mut s, &[("SELECT * FROM s FOR UPDATE", ""), ("SELECT nextval('c')", "3")]);
}
