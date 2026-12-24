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

const NO_IDENTITY: &str = "does not have a replica identity and publishes";

#[test]
fn a_referential_action_needs_a_replica_identity_to_publish() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE par(id int PRIMARY KEY)", "CREATE TABLE ch(id int REFERENCES par ON DELETE CASCADE ON UPDATE CASCADE, v int)",
        "CREATE PUBLICATION pc FOR TABLE ch", "INSERT INTO par VALUES (1)", "INSERT INTO ch VALUES (1, 1)",
    ] {
        execute(&mut s, sql);
    }
    assert_eq!(seen(&mut s, "DELETE FROM par WHERE id = 1"), format!("55000 cannot delete from table \"ch\" because it {NO_IDENTITY} deletes"));
    assert_eq!(seen(&mut s, "UPDATE par SET id = 2"), format!("55000 cannot update table \"ch\" because it {NO_IDENTITY} updates"));
    assert_eq!(seen(&mut s, "SELECT count(*), min(id) FROM ch"), "1|1");
}

#[test]
fn a_table_the_statement_cannot_reach_does_not_refuse_it() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE par(a int PRIMARY KEY)", "CREATE TABLE kid() INHERITS (par)", "CREATE PUBLICATION pub2 FOR TABLE ONLY kid",
        "CREATE TABLE pa(id int, v int) PARTITION BY LIST (id)", "CREATE TABLE pa1 PARTITION OF pa FOR VALUES IN (1)",
        "CREATE TABLE pa2 PARTITION OF pa FOR VALUES IN (2) PARTITION BY LIST (v)",
        "CREATE TABLE pa21 PARTITION OF pa2 DEFAULT", "CREATE PUBLICATION pub3 FOR TABLE pa2",
        "UPDATE ONLY par SET a = a + 10", "UPDATE pa SET v = 5 WHERE id = 1", "DELETE FROM ONLY par", "DELETE FROM pa WHERE id = 1",
    ] {
        execute(&mut s, sql);
    }
    assert_eq!(seen(&mut s, "UPDATE pa SET v = 5"), format!("55000 cannot update table \"pa21\" because it {NO_IDENTITY} updates"));
    assert_eq!(seen(&mut s, "DELETE FROM par"), format!("55000 cannot delete from table \"kid\" because it {NO_IDENTITY} deletes"));
}

#[test]
fn a_view_is_made_over_a_recursive_query_with_search_or_cycle() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    let r = "WITH RECURSIVE r(n) AS (VALUES (1) UNION ALL SELECT n + 1 FROM r WHERE n < 3)";
    for (name, clause) in [
        ("v1", "SEARCH DEPTH FIRST BY n SET o"),
        ("v2", "CYCLE n SET cy USING pa"),
        ("v3", "SEARCH BREADTH FIRST BY n SET o CYCLE n SET cy USING pa"),
    ] {
        execute(&mut s, &format!("CREATE VIEW {name} AS {r} {clause} SELECT n FROM r"));
        assert_eq!(seen(&mut s, &format!("SELECT * FROM {name}")), "1; 2; 3");
        // The definition reads back as a view that answers alike.
        let text = seen(&mut s, &format!("SELECT pg_get_viewdef('{name}')"));
        execute(&mut s, &format!("CREATE VIEW {name}_again AS {}", text.trim_end_matches(';')));
        assert_eq!(seen(&mut s, &format!("SELECT * FROM {name}_again")), "1; 2; 3", "{text}");
    }
}
