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
fn also_rules_fire_beside_automatic_view_updates() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (id int, v int DEFAULT 7)");
    execute(&mut s, "CREATE TABLE log (op int, o int, n int)");
    execute(&mut s, "CREATE VIEW w AS SELECT id AS k, v AS x FROM t WHERE id > 0");
    execute(&mut s, "CREATE RULE i AS ON INSERT TO w DO ALSO INSERT INTO log VALUES (1, NULL, new.x)");
    execute(&mut s, "CREATE RULE u AS ON UPDATE TO w DO ALSO INSERT INTO log VALUES (2, old.x, new.x)");
    execute(&mut s, "CREATE RULE d AS ON DELETE TO w DO ALSO INSERT INTO log VALUES (3, old.x, NULL)");
    // The base default fills the table; the view has none, so NEW.x is null.
    execute(&mut s, "INSERT INTO w (k) VALUES (1)");
    execute(&mut s, "UPDATE w SET x = x + 1 WHERE k = 1");
    execute(&mut s, "DELETE FROM w WHERE x = 8");
    let int = Datum::Int4;
    assert_eq!(
        rows(&mut s, "SELECT op, o, n FROM log ORDER BY op"),
        vec![
            vec![int(1), Datum::Null, Datum::Null],
            vec![int(2), int(7), int(8)],
            vec![int(3), int(8), Datum::Null],
        ]
    );
    assert_eq!(rows(&mut s, "SELECT id FROM t"), Vec::<Vec<Datum>>::new());
}
