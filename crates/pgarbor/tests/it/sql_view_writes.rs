//! Writing through a view takes the privileges of the caller on the view and those of the view's owner on
//! the table under it, and errors do not show what the caller may not read.

use crate::support;

use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use support::{execute, rows, seen, session};

const NO_VIEW: &str = "42501 permission denied for view v";
const NO_TABLE: &str = "42501 permission denied for table b";

fn run(s: &mut Session, script: &[&str]) {
    for sql in script {
        execute(s, sql);
    }
}

/// Views on `b`: `v`, `n` over `v` (both of role `w`), and `i` with security_invoker.
fn views(db: &Database) -> Session {
    let mut s = session(db, "main");
    run(&mut s, &[
        "CREATE ROLE u",
        "CREATE ROLE w",
        "CREATE TABLE b(id int PRIMARY KEY, v int, s text DEFAULT 'secret')",
        "INSERT INTO b VALUES (1, 1), (2, 2), (3, 3)",
        "CREATE VIEW v AS SELECT id, v FROM b",
        "CREATE VIEW i WITH (security_invoker) AS SELECT id, v FROM b",
        "CREATE VIEW n AS SELECT id, v FROM v",
        "ALTER VIEW v OWNER TO w",
        "ALTER VIEW n OWNER TO w",
    ]);
    s
}

fn check(s: &mut Session, cases: &[(&str, &str)]) {
    for (sql, expected) in cases {
        assert_eq!(seen(s, sql), *expected, "{sql}");
    }
}

#[test]
fn a_write_needs_the_caller_on_the_view_and_its_owner_on_the_table() {
    let db = Database::in_memory().expect("create");
    let mut s = views(&db);
    run(&mut s, &["GRANT ALL ON b TO u", "SET ROLE u"]);
    check(&mut s, &[
        ("INSERT INTO v VALUES (4, 4)", NO_VIEW),
        ("UPDATE v SET v = 9", NO_VIEW),
        ("DELETE FROM v", NO_VIEW),
        ("MERGE INTO v USING (VALUES (1)) k(k) ON id = k WHEN MATCHED THEN DELETE", NO_VIEW),
    ]);
    run(&mut s, &["RESET ROLE", "REVOKE ALL ON b FROM u", "GRANT ALL ON v, i, n TO u", "SET ROLE u"]);
    check(&mut s, &[
        ("INSERT INTO v VALUES (4, 4)", NO_TABLE),
        ("UPDATE v SET v = 9", NO_TABLE),
        ("DELETE FROM v", NO_TABLE),
        ("INSERT INTO i VALUES (4, 4)", NO_TABLE),
        ("DELETE FROM i", NO_TABLE),
    ]);
    run(&mut s, &["RESET ROLE", "GRANT SELECT, INSERT, UPDATE, DELETE ON b TO w", "SET ROLE u"]);
    check(&mut s, &[
        ("INSERT INTO v VALUES (4, 4) RETURNING id", "4"),
        ("UPDATE v SET v = 9 WHERE id = 4 RETURNING v", "9"),
        ("DELETE FROM v WHERE id = 4 RETURNING id", "4"),
        ("INSERT INTO n VALUES (5, 5) RETURNING id", "5"),
        ("MERGE INTO n USING (VALUES (5)) k(k) ON id = k WHEN MATCHED THEN DELETE RETURNING id", "5"),
        ("UPDATE i SET v = 1", NO_TABLE),
        ("DELETE FROM b", NO_TABLE),
    ]);
}

#[test]
fn column_privileges_on_a_view_limit_writes() {
    let db = Database::in_memory().expect("create");
    let mut s = views(&db);
    run(&mut s, &["GRANT SELECT, INSERT, UPDATE, DELETE ON b TO w", "GRANT UPDATE (v) ON v TO u", "SET ROLE u"]);
    check(&mut s, &[
        ("UPDATE v SET v = 1", ""),
        ("UPDATE v SET v = 1 WHERE id = 1", NO_VIEW),
        ("UPDATE v SET id = 8", NO_VIEW),
        ("UPDATE v SET v = v + 1", NO_VIEW),
        ("DELETE FROM v", NO_VIEW),
    ]);
    run(&mut s, &["RESET ROLE", "GRANT SELECT (v), INSERT (id) ON v TO u", "SET ROLE u"]);
    check(&mut s, &[
        ("UPDATE v SET v = v + 1", ""),
        ("UPDATE v SET v = v + 1 RETURNING id", NO_VIEW),
        ("INSERT INTO v(id) VALUES (6)", ""),
        ("INSERT INTO v(id) VALUES (7) RETURNING id", NO_VIEW),
        ("INSERT INTO v(id, v) VALUES (7, 7)", NO_VIEW),
        ("RESET ROLE", ""),
        ("SELECT id, v FROM b ORDER BY id", "1|2; 2|2; 3|2; 6|NULL"),
    ]);
}

#[test]
fn a_write_that_reads_its_target_needs_select() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    let denied = "42501 permission denied for table a";
    run(&mut s, &[
        "CREATE ROLE u",
        "CREATE TABLE a(id int PRIMARY KEY, v int)",
        "INSERT INTO a VALUES (1, 1)",
        "GRANT INSERT, UPDATE ON a TO u",
        "SET ROLE u",
    ]);
    check(&mut s, &[
        ("INSERT INTO a VALUES (2, 2)", ""),
        ("INSERT INTO a VALUES (3, 3) RETURNING id", denied),
        ("INSERT INTO a VALUES (1, 5) ON CONFLICT DO NOTHING", ""),
        ("INSERT INTO a VALUES (1, 5) ON CONFLICT (id) DO NOTHING", denied),
        ("INSERT INTO a VALUES (1, 5) ON CONFLICT (id) DO UPDATE SET v = 5", denied),
        ("UPDATE a SET v = 6", ""),
        ("UPDATE a SET v = 6 WHERE id = 1", denied),
        ("UPDATE a SET v = 6 RETURNING 1", "1; 1"),
    ]);
    run(&mut s, &["RESET ROLE", "GRANT SELECT (id) ON a TO u", "SET ROLE u"]);
    check(&mut s, &[
        ("INSERT INTO a VALUES (3, 3) RETURNING id", "3"),
        ("INSERT INTO a VALUES (1, 5) ON CONFLICT (id) DO NOTHING", ""),
        ("INSERT INTO a VALUES (1, 5) ON CONFLICT (id) DO UPDATE SET v = 5", ""),
        ("INSERT INTO a VALUES (1, 5) ON CONFLICT (id) DO UPDATE SET v = excluded.v", denied),
        ("INSERT INTO a VALUES (1, 5) ON CONFLICT (id) DO UPDATE SET v = a.v", denied),
        ("UPDATE a SET v = 6 WHERE id = 1 RETURNING id", "1"),
        ("UPDATE a SET v = 6 RETURNING *", denied),
    ]);
}

#[test]
fn rules_need_no_select_on_a_target_that_is_only_written() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    run(&mut s, &[
        "CREATE ROLE u",
        "CREATE TABLE rs(a int)",
        "CREATE TABLE lg(a int)",
        "INSERT INTO rs VALUES (1)",
        "CREATE RULE r AS ON UPDATE TO rs DO ALSO INSERT INTO lg VALUES (new.a)",
        "GRANT UPDATE ON rs TO u",
        "SET ROLE u",
    ]);
    check(&mut s, &[
        ("UPDATE rs SET a = 2", ""),
        ("UPDATE rs SET a = a + 1", "42501 permission denied for table rs"),
        ("RESET ROLE", ""),
        ("SELECT * FROM rs, lg", "2|2"),
    ]);
}

/// The error of `sql` with its DETAIL.
fn failure(s: &mut Session, sql: &str) -> (String, Option<String>) {
    let e = s.simple_query(sql).expect_err(sql);
    (e.message.clone(), e.detail.clone())
}

#[test]
fn errors_show_only_the_columns_the_caller_may_read_or_wrote() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    run(&mut s, &[
        "CREATE ROLE u",
        "CREATE TABLE t(id int PRIMARY KEY, secret text UNIQUE, v int CHECK (v < 10), n int NOT NULL DEFAULT 1)",
        "INSERT INTO t VALUES (1, 's1', 1), (2, 's2', 2)",
        "CREATE VIEW v AS SELECT id, v, n FROM t",
        "CREATE VIEW vc AS SELECT id, v FROM t WHERE v > 0 WITH CHECK OPTION",
        "CREATE TABLE par(k int PRIMARY KEY)",
        "INSERT INTO par VALUES (1)",
        "CREATE TABLE ch(k int REFERENCES par)",
        "INSERT INTO ch VALUES (1)",
        "CREATE VIEW parv AS SELECT k FROM par",
        "CREATE VIEW chv AS SELECT k FROM ch",
        "GRANT ALL ON v, vc, parv, chv TO u",
        "SET ROLE u",
    ]);
    let mut details = |cases: &[(&str, Option<&str>)], before: &[&str]| {
        run(&mut s, before);
        for (sql, detail) in cases {
            assert_eq!(failure(&mut s, sql).1.as_deref(), *detail, "{sql}");
        }
    };
    details(&[
        ("UPDATE v SET v = 20 WHERE id = 1", Some("Failing row contains (v) = (20).")),
        ("INSERT INTO v VALUES (5, 5, NULL)", Some("Failing row contains (id, v, n) = (5, 5, null).")),
        ("INSERT INTO v VALUES (1, 1, 1)", None),
        ("UPDATE vc SET v = 0 WHERE id = 1", Some("Failing row contains (v) = (0).")),
        ("INSERT INTO chv VALUES (9)", Some("Key is not present in table \"par\".")),
        ("DELETE FROM parv", Some("Key is still referenced from table \"ch\".")),
    ], &[]);
    details(&[
        ("INSERT INTO v VALUES (1, 1, 1)", Some("Key (id)=(1) already exists.")),
        ("UPDATE v SET v = 20 WHERE id = 1", Some("Failing row contains (id, v) = (1, 20).")),
    ], &["RESET ROLE", "GRANT SELECT (id) ON t TO u", "SET ROLE u"]);
    details(
        &[("UPDATE t SET v = 20 WHERE id = 1", Some("Failing row contains (1, s1, 20, 1)."))],
        &["RESET ROLE", "GRANT ALL ON t TO u", "SET ROLE u"],
    );
    details(
        &[("UPDATE t SET v = 20 WHERE id = 1", None), ("INSERT INTO t VALUES (1)", None)],
        &["RESET ROLE", "ALTER TABLE t ENABLE ROW LEVEL SECURITY", "CREATE POLICY p ON t USING (true)", "SET ROLE u"],
    );
}

#[test]
fn a_column_grant_lets_the_role_read_that_column_only() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE cg(a int, b int)");
    execute(&mut s, "INSERT INTO cg VALUES (1, 2)");
    execute(&mut s, "CREATE ROLE cgr");
    execute(&mut s, "GRANT SELECT (a) ON cg TO cgr");
    execute(&mut s, "SET ROLE cgr");
    assert_eq!(rows(&mut s, "SELECT a FROM cg"), vec![vec![Datum::Int4(1)]]);
    assert_eq!(rows(&mut s, "SELECT count(*) FROM cg"), vec![vec![Datum::Int8(1)]]);
    for sql in [
        "SELECT b FROM cg",
        "SELECT * FROM cg",
        "SELECT a FROM cg WHERE b = 2",
        "SELECT cg FROM cg",
        "SELECT x.a FROM cg x JOIN cg y ON x.b = y.b",
        "COPY cg TO STDOUT",
    ] {
        let error = s.simple_query(sql).expect_err(sql);
        assert_eq!((error.sqlstate.code(), error.message.clone()), ("42501", "permission denied for table cg".to_string()), "{sql}");
    }
}

#[test]
fn an_upsert_through_views_needs_update_on_every_level_for_the_assigned_columns() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    run(&mut s, &[
        "CREATE ROLE u",
        "CREATE ROLE w",
        "CREATE TABLE b(id int PRIMARY KEY, v int, s int)",
        "CREATE VIEW v AS SELECT * FROM b",
        "GRANT SELECT, INSERT, UPDATE ON b TO u",
        "ALTER VIEW v OWNER TO u",
        "GRANT SELECT, INSERT ON v TO w",
        "CREATE VIEW n AS SELECT id AS a, v AS c FROM v",
        "ALTER VIEW n OWNER TO w",
    ]);
    let upsert = "INSERT INTO n VALUES (1, 1) ON CONFLICT (a) DO UPDATE SET c = 9";
    check(&mut s, &[(upsert, NO_VIEW)]);
    execute(&mut s, "GRANT UPDATE (s) ON v TO w");
    check(&mut s, &[(upsert, NO_VIEW), ("SELECT count(*) FROM b", "0")]);
    execute(&mut s, "GRANT UPDATE (v) ON v TO w");
    run(&mut s, &[upsert, upsert]);
    assert_eq!(seen(&mut s, "SELECT v FROM b"), "9");
}
