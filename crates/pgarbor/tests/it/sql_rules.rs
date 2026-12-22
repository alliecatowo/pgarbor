//! Rewrite rules beyond the recorded cases: rule-taking views, renames, and views over views.
use crate::support;
use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

#[test]
fn a_view_with_instead_rules_writes_through_them() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE q (id int PRIMARY KEY, v int)");
    execute(&mut s, "CREATE VIEW vq AS SELECT * FROM q");
    execute(&mut s, "CREATE RULE i AS ON INSERT TO vq DO INSTEAD INSERT INTO q VALUES (new.id, new.v)");
    execute(&mut s, "CREATE RULE u AS ON UPDATE TO vq DO INSTEAD UPDATE q SET v = new.v WHERE id = old.id");
    execute(&mut s, "CREATE RULE d AS ON DELETE TO vq DO INSTEAD DELETE FROM q WHERE id = old.id");
    execute(&mut s, "INSERT INTO vq VALUES (1, 1), (2, 2)");
    execute(&mut s, "INSERT INTO vq SELECT 3, 3");
    execute(&mut s, "UPDATE vq SET v = v * 10 WHERE id > 1");
    execute(&mut s, "DELETE FROM vq WHERE id = 1");
    assert_eq!(
        rows(&mut s, "SELECT id, v FROM q ORDER BY id"),
        vec![vec![Datum::Int4(2), Datum::Int4(20)], vec![Datum::Int4(3), Datum::Int4(30)]]
    );
}

#[test]
fn renaming_a_name_that_rule_text_spells_is_refused() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (a int)");
    execute(&mut s, "CREATE TABLE log (a int)");
    execute(&mut s, "CREATE RULE r AS ON INSERT TO t DO ALSO INSERT INTO log VALUES (new.a)");
    execute(&mut s, "CREATE SCHEMA other");
    for sql in ["ALTER TABLE log RENAME TO log2", "ALTER TABLE t RENAME COLUMN a TO b", "ALTER TABLE log SET SCHEMA other"] {
        let error = s.simple_query(sql).expect_err(sql);
        assert_eq!(error.sqlstate.code(), "0A000", "{sql}");
    }
}

#[test]
fn a_view_over_a_view_keeps_referring_to_it() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE VIEW a AS SELECT 1 AS x");
    execute(&mut s, "CREATE VIEW b AS SELECT * FROM a");
    execute(&mut s, "CREATE OR REPLACE VIEW a AS SELECT 2 AS x");
    assert_eq!(rows(&mut s, "SELECT x FROM b"), vec![vec![Datum::Int4(2)]]);
}

#[test]
fn other_rules_stop_a_view_from_updating_itself() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (a int)");
    execute(&mut s, "CREATE VIEW v AS SELECT a FROM t");
    execute(&mut s, "CREATE RULE r AS ON INSERT TO v WHERE NEW.a > 0 DO INSTEAD INSERT INTO t VALUES (NEW.a)");
    let outcome = format!("{:?}", s.simple_query("INSERT INTO v VALUES (1)"));
    assert!(outcome.contains("cannot insert into view"), "{outcome}");
    assert!(outcome.contains("conditional DO INSTEAD rules"), "{outcome}");
    let outcome = format!("{:?}", s.simple_query("MERGE INTO v USING (VALUES (1)) s(a) ON v.a = s.a WHEN NOT MATCHED THEN INSERT VALUES (s.a)"));
    assert!(outcome.contains("cannot execute MERGE on relation"), "{outcome}");
    // A DO ALSO rule is refused rather than silently skipped.
    execute(&mut s, "CREATE RULE also AS ON DELETE TO v DO ALSO SELECT 1");
    let outcome = format!("{:?}", s.simple_query("DELETE FROM v"));
    assert!(outcome.contains("DO ALSO rules"), "{outcome}");
    assert_eq!(rows(&mut s, "SELECT count(*) FROM t"), rows(&mut s, "SELECT 0::bigint"));
}

#[test]
fn network_and_money_columns_can_be_hash_and_brin_indexed() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE n (i inet, c cidr, m macaddr, e macaddr8, p money)");
    for (col, value) in [("i", "10.0.0.1"), ("c", "10.0.0.0/8"), ("m", "08:00:2b:01:02:03"), ("e", "08:00:2b:01:02:03:04:05"), ("p", "1.50")] {
        // money has only a btree operator class, as in PostgreSQL.
        let method = if col == "p" { "btree" } else { "hash" };
        execute(&mut s, &format!("CREATE INDEX ON n USING {method} ({col})"));
        execute(&mut s, &format!("INSERT INTO n ({col}) VALUES ('{value}')"));
        assert_eq!(rows(&mut s, &format!("SELECT count(*) FROM n WHERE {col} = '{value}'")), rows(&mut s, "SELECT 1::bigint"));
    }
    execute(&mut s, "CREATE INDEX ON n USING brin (i inet_minmax_ops)");
}

#[test]
fn prepared_statements_are_rewritten_by_rules() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (a int)");
    execute(&mut s, "CREATE TABLE log (a int)");
    // Prepared before the rule exists: EXECUTE must see it too.
    execute(&mut s, "PREPARE early AS INSERT INTO t VALUES (3)");
    execute(&mut s, "CREATE RULE r AS ON INSERT TO t DO INSTEAD INSERT INTO log VALUES (new.a)");
    execute(&mut s, "EXECUTE early");
    execute(&mut s, "PREPARE p AS INSERT INTO t VALUES (1)");
    execute(&mut s, "EXECUTE p");
    execute(&mut s, "PREPARE p2(int) AS INSERT INTO t VALUES ($1)");
    execute(&mut s, "EXECUTE p2(7)");
    execute(&mut s, "CREATE VIEW v AS SELECT a FROM t");
    execute(&mut s, "CREATE RULE i AS ON INSERT TO v DO INSTEAD INSERT INTO log VALUES (new.a)");
    execute(&mut s, "PREPARE pv(int) AS INSERT INTO v VALUES ($1)");
    execute(&mut s, "EXECUTE pv(9)");
    let error = s.simple_query("EXPLAIN EXECUTE pv(9)").expect_err("no plan for a rewritten statement");
    assert_eq!(error.sqlstate.code(), "0A000", "{error:?}");
    assert_eq!(rows(&mut s, "SELECT count(*) FROM t"), rows(&mut s, "SELECT 0::bigint"));
    assert_eq!(
        rows(&mut s, "SELECT a FROM log ORDER BY a"),
        [1, 3, 7, 9].map(|a| vec![Datum::Int4(a)]).to_vec()
    );
}

#[test]
fn rule_actions_use_the_owners_privileges_and_the_statement_the_invokers() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for sql in [
        "CREATE ROLE bob",
        "CREATE TABLE secret (a int)",
        "CREATE TABLE front (a int, b int)",
        "CREATE TABLE deeper (a int)",
        "CREATE RULE i AS ON INSERT TO front DO INSTEAD INSERT INTO secret VALUES (new.a) RETURNING secret.a, 0",
        "CREATE RULE n AS ON INSERT TO secret WHERE new.a > 100 DO ALSO INSERT INTO deeper VALUES (new.a)",
        "CREATE RULE u AS ON UPDATE TO front DO INSTEAD UPDATE secret SET a = new.a",
        "CREATE RULE d AS ON DELETE TO front DO INSTEAD DELETE FROM secret",
        "GRANT INSERT ON front TO bob",
        "SET ROLE bob",
        "INSERT INTO front VALUES (500, 0)",
    ] {
        execute(&mut s, sql);
    }
    let denied = |s: &mut pgarbor::Session, sql: &str, relation: &str| {
        let error = s.simple_query(sql).expect_err(sql);
        assert_eq!(error.sqlstate.code(), "42501", "{sql}: {error:?}");
        assert_eq!(error.message, format!("permission denied for table {relation}"), "{sql}");
    };
    // The rule lets bob write `secret` but not read it, and only through `front`.
    denied(&mut s, "SELECT * FROM secret", "secret");
    denied(&mut s, "INSERT INTO secret VALUES (1)", "secret");
    // What the statement itself reads stays bob's.
    denied(&mut s, "INSERT INTO front SELECT a, 0 FROM secret", "secret");
    denied(&mut s, "INSERT INTO front VALUES ((SELECT max(a) FROM secret), 0)", "secret");
    denied(&mut s, "INSERT INTO front VALUES (1, 0) RETURNING a", "front");
    denied(&mut s, "UPDATE front SET a = 2", "front");
    denied(&mut s, "DELETE FROM front", "front");
    execute(&mut s, "RESET ROLE");
    execute(&mut s, "REVOKE INSERT ON front FROM bob");
    execute(&mut s, "GRANT INSERT ON secret TO bob");
    execute(&mut s, "SET ROLE bob");
    denied(&mut s, "INSERT INTO front VALUES (6, 0)", "front");
    denied(&mut s, "PREPARE p AS INSERT INTO front VALUES (6, 0); EXECUTE p", "front");
    execute(&mut s, "RESET ROLE");
    assert_eq!(rows(&mut s, "SELECT a FROM secret"), vec![vec![Datum::Int4(500)]]);
    assert_eq!(rows(&mut s, "SELECT a FROM deeper"), vec![vec![Datum::Int4(500)]]);
}
