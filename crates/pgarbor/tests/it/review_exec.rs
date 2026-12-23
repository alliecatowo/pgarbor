//! Aggregates, cursors and concurrent index commands.

use crate::support;

use pgarbor::Database;
use support::{execute, seen, session};

#[test]
fn a_volatile_argument_is_evaluated_for_each_aggregate() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE FUNCTION add(int8, int8) RETURNS int8 LANGUAGE sql AS 'SELECT $1 + $2'",
        "CREATE FUNCTION neg(int8) RETURNS int8 LANGUAGE sql AS 'SELECT -$1'",
        "CREATE AGGREGATE a1(int8) (sfunc = add, stype = int8, initcond = '0')",
        "CREATE AGGREGATE a2(int8) (sfunc = add, stype = int8, initcond = '0', finalfunc = neg)",
        "CREATE SEQUENCE sq",
    ] {
        execute(&mut s, sql);
    }
    assert_eq!(seen(&mut s, "SELECT a1(nextval('sq')), a2(nextval('sq')) FROM generate_series(1, 3)"), "9|-12");
    assert_eq!(seen(&mut s, "SELECT currval('sq')"), "6");
}

#[test]
fn a_table_function_is_scanned_forward_only() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for from in [
        "json_table('[1,2,3]', '$[*]' COLUMNS (x int PATH '$'))",
        "xmltable('/r/x' PASSING '<r><x>1</x><x>2</x><x>3</x></r>' COLUMNS x int PATH '.')",
    ] {
        execute(&mut s, "BEGIN");
        execute(&mut s, &format!("DECLARE c CURSOR FOR SELECT * FROM {from}"));
        assert_eq!(seen(&mut s, "FETCH 2 FROM c"), "1; 2");
        assert_eq!(seen(&mut s, "FETCH BACKWARD 1 FROM c"), "55000 cursor can only scan forward", "{from}");
        execute(&mut s, "ROLLBACK");
    }
}

#[test]
fn only_an_owner_drops_an_index_concurrently() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in ["CREATE TABLE u(x int)", "CREATE UNIQUE INDEX ux ON u((x + 0))", "CREATE ROLE other", "SET ROLE other"] {
        execute(&mut s, sql);
    }
    assert_eq!(seen(&mut s, "DROP INDEX CONCURRENTLY ux"), "42501 must be owner of index ux");
    execute(&mut s, "RESET ROLE");
    execute(&mut s, "INSERT INTO u VALUES (1)");
    assert_eq!(seen(&mut s, "INSERT INTO u VALUES (1)"), "23505 duplicate key value violates unique constraint \"ux\"");
    assert_eq!(seen(&mut s, "SELECT indisvalid, indisready, indislive FROM pg_index WHERE indexrelid = 'ux'::regclass"), "t|t|t");
}

#[test]
fn a_concurrent_drop_that_gives_up_leaves_the_index_enforced() {
    let db = Database::in_memory().expect("create");
    let mut holder = session(&db, "main");
    for sql in ["CREATE TABLE u(x int)", "CREATE UNIQUE INDEX ux ON u(x)", "BEGIN", "INSERT INTO u VALUES (1)"] {
        execute(&mut holder, sql);
    }
    let mut s = session(&db, "main");
    execute(&mut s, "SET lock_timeout = '100ms'");
    assert_eq!(seen(&mut s, "DROP INDEX CONCURRENTLY ux"), "55P03 canceling statement due to lock timeout");
    execute(&mut holder, "COMMIT");
    assert_eq!(seen(&mut s, "SELECT indisvalid, indisready, indislive FROM pg_index WHERE indexrelid = 'ux'::regclass"), "f|t|t");
    assert_eq!(seen(&mut s, "INSERT INTO u VALUES (1)"), "23505 duplicate key value violates unique constraint \"ux\"");
}

#[test]
fn on_conflict_beside_an_expression_index_never_reports_the_primary_key() {
    let db = Database::in_memory().expect("create");
    let mut setup = session(&db, "main");
    execute(&mut setup, "CREATE TABLE t(id int PRIMARY KEY, e text)");
    execute(&mut setup, "CREATE FUNCTION slow(text) RETURNS text LANGUAGE plpgsql IMMUTABLE AS 'BEGIN PERFORM pg_sleep(0.002); RETURN lower($1); END'");
    execute(&mut setup, "CREATE UNIQUE INDEX ON t(slow(e))");
    std::thread::scope(|scope| {
        for writer in 0..2 {
            let db = &db;
            scope.spawn(move || {
                let mut s = session(db, "main");
                for id in 0..60 {
                    execute(&mut s, &format!("INSERT INTO t VALUES ({id}, 'w{writer}-{id}') ON CONFLICT DO NOTHING"));
                }
            });
        }
    });
    assert_eq!(seen(&mut setup, "SELECT count(*), count(DISTINCT id) FROM t"), "60|60");
}
