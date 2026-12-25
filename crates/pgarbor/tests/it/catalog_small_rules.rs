//! Partition bounds, partition creation and message rules. Results and positions from PostgreSQL 18.7.

use crate::support::{execute, rows, session};
use pgarbor::{Database, Session};

fn error(s: &mut Session, sql: &str) -> pgarbor::PgError {
    s.simple_query(sql).err().unwrap_or_else(|| panic!("{sql}: no error"))
}

#[test]
fn partition_bounds() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE c (a text) PARTITION BY RANGE (a COLLATE \"C\");
        CREATE TABLE c1 PARTITION OF c FOR VALUES FROM ('a' COLLATE \"C\") TO ('g')");
    execute(&mut s, "CREATE TABLE r (a int, b int) PARTITION BY RANGE (a, b);
        CREATE TABLE r1 PARTITION OF r FOR VALUES FROM (1, 1) TO (1, 10);
        CREATE TABLE r2 PARTITION OF r FOR VALUES FROM (1, 10) TO (1, 20)");
    let sql = "CREATE TABLE f PARTITION OF r FOR VALUES FROM (1, 10) TO (1, 15)";
    let e = error(&mut s, sql);
    assert_eq!(e.message, "partition \"f\" would overlap partition \"r2\"");
    assert_eq!(e.position, Some(sql.find("10)").expect("bound") as u32 + 1));
    execute(&mut s, "CREATE TEMP TABLE t (a int) PARTITION BY LIST (a)");
    let e = error(&mut s, "CREATE TABLE p PARTITION OF t FOR VALUES IN ('a')");
    assert_eq!(e.message, "cannot create a permanent relation as partition of temporary relation \"t\"");
}

#[test]
fn partition_of_a_table_in_use_and_function_message_level() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE p (a int) PARTITION BY LIST (a);
        CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS
          $$ BEGIN EXECUTE 'CREATE TABLE p1 PARTITION OF p FOR VALUES IN (1)'; RETURN NULL; END $$;
        CREATE TRIGGER g BEFORE INSERT ON p FOR EACH STATEMENT EXECUTE FUNCTION f()");
    assert_eq!(error(&mut s, "INSERT INTO p VALUES (1)").message,
        "cannot CREATE TABLE .. PARTITION OF \"p\" because it is being used by active queries in this session");
    execute(&mut s, "CREATE FUNCTION quiet() RETURNS bool LANGUAGE sql SET client_min_messages = error AS
        'SELECT pg_cancel_backend(999999)'");
    let out = s.simple_query("SELECT quiet()").expect("cancel");
    assert!(out.iter().all(|o| o.notices.is_empty()));
}

#[test]
fn views_of_things_the_engine_has_none_of_are_empty() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for view in ["pg_aios", "pg_backend_memory_contexts", "pg_shmem_allocations"] {
        assert!(rows(&mut s, &format!("SELECT * FROM {view}")).is_empty());
    }
}
