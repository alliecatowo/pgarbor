//! Review repairs of the 18.7 batch. Expected results are PostgreSQL 18.7's.
use pgarbor::Database;
use pgarbor_types::Datum;
use crate::support::{execute, rows, session};

#[test]
fn an_unproven_not_null_does_not_drop_a_group_key() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE g (a int, b int)");
    execute(&mut s, "INSERT INTO g VALUES (null,1),(null,2),(null,1),(null,2),(null,1),(5,5)");
    execute(&mut s, "CREATE UNIQUE INDEX ON g (a)");
    execute(&mut s, "ALTER TABLE g ADD CONSTRAINT g_nn NOT NULL a NOT VALID");
    execute(&mut s, "ANALYZE g");
    execute(&mut s, "SET enable_hashagg = off");
    let got = rows(&mut s, "SELECT coalesce(a, 0), b, count(*) FROM g GROUP BY a, b ORDER BY 1, 2");
    let row = |a, b, n| vec![Datum::Int4(a), Datum::Int4(b), Datum::Int8(n)];
    assert_eq!(got, [row(0, 1, 3), row(0, 2, 2), row(5, 5, 1)]);
}

#[test]
fn alter_table_runs_its_actions_in_the_order_of_postgresqls_passes() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    let table = |s: &mut pgarbor::Session| {
        execute(s, "DROP TABLE IF EXISTS t");
        execute(s, "CREATE TABLE t (x int, y text)");
        execute(s, "INSERT INTO t VALUES (1, 'a'), (2, 'b')");
    };
    for actions in [
        "ADD CONSTRAINT ck CHECK (x > 0), ALTER COLUMN x TYPE bigint",
        "ADD CONSTRAINT pk PRIMARY KEY (x), ALTER COLUMN x TYPE bigint",
        "ADD CONSTRAINT u UNIQUE (x), ALTER COLUMN x TYPE bigint",
        "ADD COLUMN c int GENERATED ALWAYS AS (x * 2) STORED, ALTER COLUMN x TYPE bigint",
    ] {
        table(&mut s);
        execute(&mut s, &format!("ALTER TABLE t {actions}"));
        let got = rows(&mut s, "SELECT pg_typeof(x)::text FROM t LIMIT 1");
        assert_eq!(got, [[Datum::Text("bigint".to_string())]], "{actions}");
    }
    execute(&mut s, "CREATE TABLE p (id bigint PRIMARY KEY)");
    for (actions, code) in [
        ("RENAME COLUMN x TO y2, ALTER COLUMN y2 TYPE text", "42601"),
        ("ALTER COLUMN x TYPE int, RENAME TO t2", "42601"),
        ("ADD COLUMN x3 int, DROP COLUMN x3", "42703"),
        ("ADD COLUMN d int DEFAULT 0, ALTER COLUMN d DROP DEFAULT", "42703"),
        ("ADD CONSTRAINT u UNIQUE (x), DROP CONSTRAINT u", "42704"),
        ("ADD CONSTRAINT k CHECK (x > 0), DROP CONSTRAINT k, ADD CONSTRAINT k CHECK (x > 1)", "42704"),
        ("ADD CONSTRAINT u1 UNIQUE (x), DROP COLUMN x", "42703"),
        ("ADD CONSTRAINT ck CHECK (y <> 'q'), DROP COLUMN y", "42703"),
        ("ADD CONSTRAINT fk FOREIGN KEY (x) REFERENCES p (id), ALTER x TYPE bigint", "23503"),
        ("ALTER COLUMN x TYPE bigint, ALTER COLUMN x TYPE text", "0A000"),
    ] {
        table(&mut s);
        let error = s.simple_query(&format!("ALTER TABLE t {actions}")).expect_err(actions);
        assert_eq!(error.sqlstate.code(), code, "{actions}: {}", error.message);
    }
}
