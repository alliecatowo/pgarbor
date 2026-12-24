//! SQL `EXECUTE` run by PL/pgSQL (expected values from PostgreSQL 18.6).
use pgarbor::Database;
use pgarbor_types::Datum;

use crate::support::{execute, rows, session};

#[test]
fn procedural_code_executes_prepared_statements() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE t(a int)");
    execute(s, "INSERT INTO t VALUES (1), (2)");
    execute(s, "PREPARE s(int) AS SELECT a FROM t WHERE a >= $1 ORDER BY 1");
    execute(
        s,
        "CREATE FUNCTION f() RETURNS SETOF int LANGUAGE plpgsql AS \
         $$ BEGIN RETURN QUERY EXECUTE 'execute s(2)'; END $$",
    );
    assert_eq!(rows(s, "SELECT * FROM f()"), [[Datum::Int4(2)]]);
    execute(s, "DO $$ BEGIN PREPARE d AS DELETE FROM t; EXECUTE 'execute d'; DEALLOCATE d; END $$");
    assert_eq!(rows(s, "SELECT count(*) FROM t"), [[Datum::Int8(0)]]);
    let missing = s.simple_query("DO $$ BEGIN EXECUTE 'execute d'; END $$").unwrap_err();
    assert_eq!(missing.message, "prepared statement \"d\" does not exist");
    execute(s, "PREPARE w AS SELECT * FROM t");
    execute(s, "ALTER TABLE t ADD b int");
    let changed = s.simple_query("DO $$ BEGIN EXECUTE 'execute w'; END $$").unwrap_err();
    assert_eq!(changed.message, "cached plan must not change result type");
    let cursor = s
        .simple_query("DO $$ DECLARE r record; BEGIN PREPARE e AS DELETE FROM t; FOR r IN EXECUTE 'execute e' LOOP END LOOP; END $$")
        .unwrap_err();
    assert_eq!(cursor.message, "cannot open EXECUTE query as cursor");
}
