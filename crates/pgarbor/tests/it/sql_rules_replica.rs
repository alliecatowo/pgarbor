//! Which rules fire under `session_replication_role` (PG `ev_enabled`: `O` origin, `R` replica, `A`
//! always, `D` disabled). Expected results are PostgreSQL 18.6's (rules.sql, the replica block).
use crate::support;
use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn setup() -> (Database, Session) {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE rt1(a int);
         CREATE TABLE rt2(a int);
         CREATE RULE r1 AS ON INSERT TO rt1 DO INSTEAD INSERT INTO rt2 VALUES (NEW.*)",
    );
    (db, s)
}

/// The values of `a` in `table`, as text, in order.
fn values(s: &mut Session, table: &str) -> Vec<String> {
    rows(s, &format!("SELECT a FROM {table} ORDER BY a"))
        .into_iter()
        .map(|r| match &r[0] {
            Datum::Int4(v) => v.to_string(),
            other => panic!("not an int: {other:?}"),
        })
        .collect()
}

#[test]
fn an_origin_rule_does_not_fire_under_replica_and_a_replica_rule_only_does() {
    let (_db, mut s) = setup();
    execute(&mut s, "INSERT INTO rt1 VALUES (1)");
    assert_eq!(values(&mut s, "rt2"), ["1"]);
    execute(&mut s, "SET session_replication_role = replica; INSERT INTO rt1 VALUES (2)");
    assert_eq!(values(&mut s, "rt1"), ["2"]);
    execute(&mut s, "ALTER TABLE rt1 ENABLE REPLICA RULE r1; INSERT INTO rt1 VALUES (3)");
    assert_eq!(values(&mut s, "rt2"), ["1", "3"]);
    execute(&mut s, "RESET session_replication_role; INSERT INTO rt1 VALUES (4)");
    assert_eq!(values(&mut s, "rt1"), ["2", "4"]);
}

#[test]
fn a_disabled_rule_never_fires() {
    let (_db, mut s) = setup();
    execute(&mut s, "ALTER TABLE rt1 DISABLE RULE r1; INSERT INTO rt1 VALUES (5)");
    assert_eq!(values(&mut s, "rt1"), ["5"]);
    assert!(values(&mut s, "rt2").is_empty());
}
