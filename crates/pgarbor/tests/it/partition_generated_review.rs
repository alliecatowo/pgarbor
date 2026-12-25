use crate::support;
use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

#[test]
fn routed_insert_and_upsert_use_the_leaf_generated_expression() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db,"main");
    execute(&mut s, "CREATE TABLE p (id int PRIMARY KEY, v int, g int GENERATED ALWAYS AS(v+1) STORED) PARTITION BY LIST (id)");
    execute(&mut s, "CREATE TABLE c PARTITION OF p (g GENERATED ALWAYS AS(v+10) STORED) FOR VALUES IN(1)");
    assert_eq!(rows(&mut s, "INSERT INTO p (id,v) VALUES(1,1) RETURNING g"), vec![vec![Datum::Int4(11)]]);
    assert_eq!(rows(&mut s, "INSERT INTO p (id,v) VALUES(1,2) ON CONFLICT (id) DO UPDATE SET v=excluded.v RETURNING g"), vec![vec![Datum::Int4(12)]]);
}

#[test]
fn rejected_database_config_does_not_define_a_placeholder() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db,"main");
    execute(&mut s, "CREATE ROLE reader; SET ROLE reader");
    assert_eq!(s.simple_query("ALTER DATABASE postgres SET app.settings = 'x'").unwrap_err().sqlstate.code(), "42501");
    assert_eq!(s.simple_query("SHOW app.settings").unwrap_err().sqlstate.code(), "42704");
    execute(&mut s,"RESET ROLE");
    assert_eq!(s.simple_query("ALTER DATABASE postgres SET server_version FROM CURRENT").unwrap_err().sqlstate.code(), "55P02");
}

#[test]
fn attach_refuses_a_generated_column_of_the_other_kind() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db,"main");
    execute(&mut s, "CREATE TABLE p (x int, g int GENERATED ALWAYS AS (x*3) STORED) PARTITION BY RANGE (x)");
    execute(&mut s, "CREATE TABLE c (x int, g int GENERATED ALWAYS AS (x*3) VIRTUAL)");
    let e = s.simple_query("ALTER TABLE p ATTACH PARTITION c FOR VALUES FROM (0) TO (10)").unwrap_err();
    assert_eq!(e.sqlstate.code(), "42804");
    assert_eq!(e.message, "column \"g\" inherits from generated column of different kind");
    assert_eq!(e.detail.as_deref(), Some("Parent column is STORED, child column is VIRTUAL."));
}
