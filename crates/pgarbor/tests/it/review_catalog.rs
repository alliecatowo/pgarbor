//! Ownership of publications and subscriptions, and what referential actions publish.

use crate::support;

use pgarbor::Database;
use support::{execute, seen, session};

#[test]
fn publications_and_subscriptions_follow_their_owner() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE ROLE o1", "CREATE ROLE n1", "CREATE ROLE mem", "GRANT o1 TO mem", "GRANT CREATE ON DATABASE postgres TO o1",
        "CREATE PUBLICATION p1", "ALTER PUBLICATION p1 OWNER TO o1",
        "CREATE SUBSCRIPTION s1 CONNECTION 'dbname=x' PUBLICATION p WITH (connect = false)", "ALTER SUBSCRIPTION s1 OWNER TO o1",
        "SET ROLE mem", "ALTER PUBLICATION p1 SET (publish = 'insert')", "RESET ROLE",
        "DROP OWNED BY o1",
    ] {
        execute(&mut s, sql);
    }
    // DROP OWNED drops the publication and leaves the shared subscription.
    assert_eq!(seen(&mut s, "SELECT count(*) FROM pg_publication"), "0");
    assert_eq!(seen(&mut s, "SELECT count(*) FROM pg_subscription"), "1");
    for sql in ["CREATE PUBLICATION p2", "ALTER PUBLICATION p2 OWNER TO o1", "REASSIGN OWNED BY o1 TO n1"] {
        execute(&mut s, sql);
    }
    assert_eq!(seen(&mut s, "SELECT pubowner::regrole::text FROM pg_publication"), "n1");
    assert_eq!(seen(&mut s, "SELECT subowner::regrole::text FROM pg_subscription"), "n1");
}

#[test]
fn every_database_sees_every_subscription() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE DATABASE d2");
    let mut other = db.session("main", pgarbor::SessionOptions { database: "d2".to_string(), ..Default::default() }).expect("connect");
    execute(&mut other, "CREATE SUBSCRIPTION s2 CONNECTION 'dbname=x' PUBLICATION p WITH (connect = false)");
    execute(&mut s, "CREATE SUBSCRIPTION s1 CONNECTION 'dbname=x' PUBLICATION p WITH (connect = false)");
    let all = "SELECT d.datname::text, s.subname::text FROM pg_subscription s JOIN pg_database d ON d.oid = s.subdbid ORDER BY 2";
    assert_eq!(seen(&mut s, all), "postgres|s1; d2|s2");
    assert_eq!(seen(&mut other, all), "postgres|s1; d2|s2");
    assert_eq!(seen(&mut s, "ALTER SUBSCRIPTION s2 DISABLE"), "42704 subscription \"s2\" does not exist");
    drop(other);
    assert_eq!(seen(&mut s, "DROP DATABASE d2"), "55006 database \"d2\" is being used by logical replication subscription");
}
