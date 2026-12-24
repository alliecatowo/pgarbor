//! A cursor runs its query as its rows are fetched, and keeps its tables in use until it is closed.

use crate::support;

use pgarbor::Database;
use support::{execute, seen, session};

#[test]
fn a_fetch_runs_under_the_role_of_the_moment() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE ROLE a", "CREATE ROLE b", "GRANT b TO a",
        "CREATE TABLE t(x int, owner name)",
        "INSERT INTO t VALUES (1, 'a'), (2, 'b'), (3, 'a'), (4, 'b')",
        "CREATE POLICY p ON t USING (owner = current_user)",
        "ALTER TABLE t ENABLE ROW LEVEL SECURITY",
        "GRANT SELECT ON t TO a",
        "SET ROLE a",
        "BEGIN",
        "DECLARE k CURSOR FOR SELECT x FROM t",
        "DECLARE h CURSOR WITH HOLD FOR SELECT x FROM t",
        "DECLARE n CURSOR FOR SELECT current_user::text, x FROM generate_series(1, 3) x",
    ] {
        execute(&mut s, sql);
    }
    assert_eq!(seen(&mut s, "FETCH 1 FROM n"), "a|1");
    execute(&mut s, "SET LOCAL ROLE b");
    assert_eq!(seen(&mut s, "FETCH ALL FROM k"), "2; 4");
    assert_eq!(seen(&mut s, "FETCH ALL FROM n"), "b|2; b|3");
    // What is left of a held cursor is read when its transaction commits.
    execute(&mut s, "COMMIT");
    assert_eq!(seen(&mut s, "SELECT current_user::text"), "a");
    assert_eq!(seen(&mut s, "FETCH ALL FROM h"), "2; 4");
}

#[test]
fn a_cursor_keeps_its_snapshot_and_fails_when_it_reads_the_bad_row() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE e(x int)", "INSERT INTO e VALUES (1), (2), (0), (3)",
        "BEGIN", "DECLARE k CURSOR FOR SELECT x FROM e", "DECLARE d CURSOR FOR SELECT 10 / x FROM e",
        "INSERT INTO e VALUES (9)", "DELETE FROM e WHERE x = 2",
    ] {
        execute(&mut s, sql);
    }
    assert_eq!(seen(&mut s, "FETCH ALL FROM k"), "1; 2; 0; 3");
    assert_eq!(seen(&mut s, "FETCH 2 FROM d"), "10; 5");
    execute(&mut s, "SAVEPOINT p");
    assert_eq!(seen(&mut s, "FETCH 1 FROM d"), "22012 division by zero");
    execute(&mut s, "ROLLBACK TO p");
    assert_eq!(seen(&mut s, "FETCH 1 FROM d"), "55000 portal \"d\" cannot be run");
}

#[test]
fn a_procedure_may_commit_inside_a_cursor_loop() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE e(x int)", "INSERT INTO e VALUES (1), (2), (3)",
        "CREATE PROCEDURE p() LANGUAGE plpgsql AS $$ DECLARE c CURSOR FOR SELECT x FROM e ORDER BY x; BEGIN \
         FOR r IN c LOOP INSERT INTO e VALUES (r.x + 10); COMMIT; END LOOP; END $$",
        "CALL p()",
    ] {
        execute(&mut s, sql);
    }
    assert_eq!(seen(&mut s, "SELECT x FROM e ORDER BY x"), "1; 2; 3; 11; 12; 13");
}

#[test]
fn a_table_in_use_cannot_be_changed() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE t(a int PRIMARY KEY, b int)", "INSERT INTO t VALUES (1, 1), (2, 2)",
        "CREATE MATERIALIZED VIEW m AS SELECT 1 AS a", "CREATE TABLE r(a int CONSTRAINT rk REFERENCES t)",
        "CREATE FUNCTION f() RETURNS int LANGUAGE plpgsql AS 'BEGIN TRUNCATE t CASCADE; RETURN 1; END'",
    ] {
        execute(&mut s, sql);
    }
    let used = |command: &str, name: &str| {
        format!("55006 cannot {command} \"{name}\" because it is being used by active queries in this session")
    };
    for (sql, command, name) in [
        ("DROP TABLE t CASCADE", "DROP TABLE", "t"),
        ("TRUNCATE t CASCADE", "TRUNCATE", "t"),
        ("ALTER TABLE t ADD c int", "ALTER TABLE", "t"),
        ("ALTER TABLE r DROP CONSTRAINT rk", "ALTER TABLE", "t"),
        ("CREATE INDEX ON t(b)", "CREATE INDEX", "t"),
        ("REFRESH MATERIALIZED VIEW m", "REFRESH MATERIALIZED VIEW", "m"),
    ] {
        for open in ["BEGIN", "DECLARE k CURSOR FOR SELECT * FROM t, m", "FETCH ALL FROM k"] {
            execute(&mut s, open);
        }
        assert_eq!(seen(&mut s, sql), used(command, name), "{sql}");
        execute(&mut s, "ROLLBACK");
    }
    assert_eq!(seen(&mut s, "SELECT f() FROM t"), used("TRUNCATE", "t"));
    let in_loop = "DO $$ DECLARE r record; BEGIN FOR r IN SELECT * FROM t LOOP TRUNCATE t CASCADE; END LOOP; END $$";
    assert_eq!(seen(&mut s, in_loop), used("TRUNCATE", "t"));
    for sql in [
        // A closed cursor, one that was rolled back and one that is held use nothing.
        "BEGIN", "DECLARE k CURSOR FOR SELECT * FROM t", "CLOSE k", "SAVEPOINT p",
        "DECLARE k CURSOR FOR SELECT * FROM t", "ROLLBACK TO p", "DECLARE h CURSOR WITH HOLD FOR SELECT a FROM t", "COMMIT",
        "TRUNCATE t CASCADE",
        // The cursor is closed before ON COMMIT DROP.
        "BEGIN", "CREATE TEMP TABLE d(a int) ON COMMIT DROP", "DECLARE k CURSOR FOR SELECT * FROM d", "COMMIT",
    ] {
        execute(&mut s, sql);
    }
    assert_eq!(seen(&mut s, "FETCH ALL FROM h"), "1; 2");
}

/// Roles `a` (also a member of `b`) and `b`, and a table of which each sees only its own rows.
const OWNED_ROWS: [&str; 8] = [
    "CREATE ROLE a", "CREATE ROLE b", "GRANT b TO a", "CREATE TABLE t(x int, owner name)",
    "INSERT INTO t VALUES (1, 'a'), (2, 'b'), (3, 'a'), (4, 'b'), (5, 'a')",
    "CREATE POLICY p ON t USING (owner = current_user)", "ALTER TABLE t ENABLE ROW LEVEL SECURITY",
    "GRANT SELECT ON t TO a, b",
];

#[test]
fn going_back_reads_the_rows_again_under_the_role_of_the_moment() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    OWNED_ROWS.iter().for_each(|sql| execute(&mut s, sql));
    for sql in ["SET ROLE a", "BEGIN", "DECLARE c SCROLL CURSOR FOR SELECT x, current_user::text FROM t"] {
        execute(&mut s, sql);
    }
    assert_eq!(seen(&mut s, "FETCH 2 FROM c"), "1|a; 3|a");
    execute(&mut s, "SET LOCAL ROLE b");
    assert_eq!(seen(&mut s, "FETCH BACKWARD 1 FROM c"), "2|b");
    assert_eq!(seen(&mut s, "FETCH 1 FROM c"), "4|b");
    execute(&mut s, "ROLLBACK");

    // At commit a SCROLL cursor WITH HOLD runs from the start again, another one reads on.
    for sql in [
        "BEGIN", "DECLARE s SCROLL CURSOR WITH HOLD FOR SELECT x, current_user::text FROM t",
        "DECLARE n NO SCROLL CURSOR WITH HOLD FOR SELECT x, current_user::text FROM t",
    ] {
        execute(&mut s, sql);
    }
    assert_eq!(seen(&mut s, "FETCH 1 FROM s"), "1|a");
    assert_eq!(seen(&mut s, "FETCH 1 FROM n"), "1|a");
    execute(&mut s, "SET LOCAL ROLE b");
    execute(&mut s, "COMMIT");
    assert_eq!(seen(&mut s, "FETCH ABSOLUTE 1 FROM s"), "2|b");
    assert_eq!(seen(&mut s, "FETCH ALL FROM n"), "2|b; 4|b");
}

#[test]
fn a_cursor_of_a_security_definer_function_reads_with_the_rights_of_its_reader() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    OWNED_ROWS.iter().for_each(|sql| execute(&mut s, sql));
    for sql in [
        "GRANT CREATE ON SCHEMA public TO b",
        "CREATE FUNCTION o(refcursor) RETURNS refcursor LANGUAGE plpgsql SECURITY DEFINER AS \
         $$ BEGIN OPEN $1 FOR SELECT x, current_user::text FROM t; RETURN $1; END $$",
        "ALTER FUNCTION o OWNER TO b", "SET ROLE a", "BEGIN",
    ] {
        execute(&mut s, sql);
    }
    assert_eq!(seen(&mut s, "SELECT o('k')"), "k");
    assert_eq!(seen(&mut s, "FETCH ALL FROM k"), "1|a; 3|a; 5|a");
}

#[test]
fn a_failed_fetch_leaves_a_cursor_that_cannot_be_run() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in ["BEGIN", "DECLARE c NO SCROLL CURSOR FOR SELECT x FROM generate_series(1, 3) x"] {
        execute(&mut s, sql);
    }
    assert_eq!(seen(&mut s, "FETCH 1 FROM c"), "1");
    execute(&mut s, "SAVEPOINT q");
    assert_eq!(seen(&mut s, "FETCH -1 FROM c"), "55000 cursor can only scan forward");
    execute(&mut s, "ROLLBACK TO q");
    assert_eq!(seen(&mut s, "FETCH 1 FROM c"), "55000 portal \"c\" cannot be run");
    execute(&mut s, "ROLLBACK");
    // The rows of a sample are drawn in one pass.
    for sql in ["CREATE TABLE t(x int)", "BEGIN", "DECLARE c CURSOR FOR SELECT x FROM t TABLESAMPLE SYSTEM (100)"] {
        execute(&mut s, sql);
    }
    assert_eq!(seen(&mut s, "FETCH -1 FROM c"), "55000 cursor can only scan forward");
}

#[test]
fn a_function_may_declare_a_cursor_for_the_client() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE t(x int)", "INSERT INTO t SELECT generate_series(1, 5)",
        "DO $$ BEGIN EXECUTE 'DECLARE c CURSOR WITH HOLD FOR SELECT x FROM t'; END $$",
    ] {
        execute(&mut s, sql);
    }
    assert_eq!(seen(&mut s, "FETCH 2 FROM c"), "1; 2");
    for sql in [
        "CLOSE c",
        "CREATE PROCEDURE p() LANGUAGE plpgsql AS $$ BEGIN \
         EXECUTE 'DECLARE c CURSOR WITH HOLD FOR SELECT x FROM t'; DELETE FROM t WHERE x = 1; COMMIT; END $$",
        "CALL p()",
    ] {
        execute(&mut s, sql);
    }
    assert_eq!(seen(&mut s, "FETCH ALL FROM c"), "1; 2; 3; 4; 5");
    execute(&mut s, "CREATE FUNCTION h(int) RETURNS int LANGUAGE plpgsql AS \
        $$ BEGIN EXECUTE 'DECLARE z CURSOR WITH HOLD FOR SELECT 1'; RETURN $1; END $$");
    assert_eq!(
        seen(&mut s, "CREATE MATERIALIZED VIEW m AS SELECT h(x) FROM t"),
        "42501 cannot create a cursor WITH HOLD within security-restricted operation"
    );
}

#[test]
fn a_cursor_on_a_view_reads_under_the_role_of_the_moment_and_a_revoke_comes_too_late() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    OWNED_ROWS.iter().for_each(|sql| execute(&mut s, sql));
    for sql in [
        "CREATE VIEW owned AS SELECT x, current_user::text FROM t",
        "ALTER VIEW owned OWNER TO b",
        "CREATE VIEW invoked WITH (security_invoker) AS SELECT x, current_user::text FROM t",
        "GRANT SELECT ON owned, invoked TO a, b",
        "SET ROLE a", "BEGIN",
        "DECLARE d SCROLL CURSOR FOR SELECT * FROM owned",
        "DECLARE i SCROLL CURSOR FOR SELECT * FROM invoked",
    ] {
        execute(&mut s, sql);
    }
    assert_eq!(seen(&mut s, "FETCH 1 FROM d"), "1|a");
    assert_eq!(seen(&mut s, "FETCH 1 FROM i"), "1|a");
    execute(&mut s, "SET LOCAL ROLE b");
    assert_eq!(seen(&mut s, "FETCH ALL FROM d"), "2|b; 4|b");
    assert_eq!(seen(&mut s, "FETCH ALL FROM i"), "2|b; 4|b");
    assert_eq!(seen(&mut s, "FETCH BACKWARD ALL FROM i"), "4|b; 2|b");
    execute(&mut s, "COMMIT");
    for sql in ["RESET ROLE", "BEGIN", "SET LOCAL ROLE a", "DECLARE r CURSOR FOR SELECT x FROM t", "RESET ROLE",
        "REVOKE SELECT ON t FROM a", "SET LOCAL ROLE a",
    ] {
        execute(&mut s, sql);
    }
    assert_eq!(seen(&mut s, "FETCH ALL FROM r"), "1; 3; 5");
    execute(&mut s, "ROLLBACK");
    // A view is not in use once the cursor's query was rewritten; its table is.
    for sql in ["BEGIN", "DECLARE d CURSOR FOR SELECT * FROM owned", "ALTER VIEW owned RENAME TO renamed"] {
        execute(&mut s, sql);
    }
    assert_eq!(
        seen(&mut s, "ALTER TABLE t DISABLE ROW LEVEL SECURITY"),
        "55006 cannot ALTER TABLE \"t\" because it is being used by active queries in this session"
    );
}

#[test]
fn a_cursor_parameter_that_needs_quoting_can_be_passed() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        r#"CREATE FUNCTION f() RETURNS int LANGUAGE plpgsql AS $$
           DECLARE c CURSOR ("My Arg" int) FOR SELECT "My Arg"; x int;
           BEGIN OPEN c(5); FETCH c INTO x; CLOSE c; RETURN x; END $$"#,
    );
    assert_eq!(seen(&mut s, "SELECT f()"), "5");
}

#[test]
fn a_zero_fetch_from_a_refcursor_over_a_data_change_still_runs_it() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE r212 (x int)",
        "CREATE FUNCTION open_ret() RETURNS refcursor LANGUAGE plpgsql AS $$ DECLARE c refcursor := 'c'; BEGIN OPEN c FOR INSERT INTO r212 VALUES (1), (2) RETURNING x; RETURN c; END $$",
        "BEGIN",
        "SELECT open_ret()",
    ] {
        execute(&mut s, sql);
    }
    // PostgreSQL: the insert runs at the first FETCH, even a FETCH FORWARD 0 that returns nothing.
    assert_eq!(seen(&mut s, "FETCH FORWARD 0 FROM c"), "");
    assert_eq!(seen(&mut s, "SELECT count(*)::text FROM r212"), "2");
    assert_eq!(seen(&mut s, "FETCH ALL FROM c"), "1; 2");
    assert_eq!(seen(&mut s, "FETCH FORWARD 0 FROM c"), "");
    execute(&mut s, "COMMIT");
}

#[test]
fn a_for_loop_over_a_dynamic_cursor_command_is_refused_and_a_standalone_one_runs() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t212c (x int)");
    execute(&mut s, "INSERT INTO t212c VALUES (1), (2)");
    execute(&mut s, "BEGIN");
    execute(&mut s, "DECLARE other212 CURSOR FOR SELECT x FROM t212c");
    // PostgreSQL 18.6 `_SPI_cursor_open`: a cursor command cannot open a cursor. Each error is rolled back to a savepoint.
    execute(&mut s, "SAVEPOINT s1");
    assert_eq!(
        seen(&mut s, "DO $$ DECLARE r record; BEGIN FOR r IN EXECUTE 'CLOSE other212' LOOP END LOOP; END $$"),
        "42P11 cannot open CLOSE CURSOR query as cursor"
    );
    execute(&mut s, "ROLLBACK TO s1");
    assert_eq!(seen(&mut s, "FETCH FORWARD 1 FROM other212"), "1");
    // A standalone EXECUTE still runs the command.
    execute(&mut s, "SAVEPOINT s2");
    execute(&mut s, "DO $$ BEGIN EXECUTE 'CLOSE other212'; END $$");
    assert_eq!(seen(&mut s, "FETCH FORWARD 1 FROM other212"), "34000 cursor \"other212\" does not exist");
    execute(&mut s, "ROLLBACK TO s2");
    execute(&mut s, "COMMIT");
}

#[test]
fn a_refresh_may_not_put_a_multirange_into_the_temporary_schema() {
    let db = pgarbor::Database::in_memory().expect("create");
    let mut s = crate::support::session(&db, "main");
    for sql in [
        "create function mr_action() returns bool language sql as 'select true'",
        "create materialized view mr_mv as select mr_action() with no data",
        "create or replace function mr_action() returns bool language sql as \
         'create type public.mr_range as range (subtype = int4, multirange_type_name = pg_temp.mr_multi); select true'",
    ] {
        crate::support::execute(&mut s, sql);
    }
    assert_eq!(
        crate::support::seen(&mut s, "refresh materialized view mr_mv"),
        "42501 cannot create a type in a temporary schema within security-restricted operation"
    );
}
