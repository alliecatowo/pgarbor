//! View and base table defaults on writes through an updatable view (issue #75).

use crate::support;

use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn setup() -> (Database, Session) {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t(id int, c int DEFAULT 10)");
    execute(&mut s, "CREATE VIEW v AS SELECT id, c FROM t");
    (db, s)
}

fn values(s: &mut Session) -> Vec<Datum> {
    rows(s, "SELECT c FROM t ORDER BY id").into_iter().map(|mut r| r.remove(0)).collect()
}

#[test]
fn null_view_default_leaves_the_base_default() {
    let (_db, mut s) = setup();
    execute(&mut s, "ALTER VIEW v ALTER COLUMN c SET DEFAULT NULL");
    execute(&mut s, "INSERT INTO v (id) VALUES (1)");
    execute(&mut s, "INSERT INTO v VALUES (2, DEFAULT)");
    execute(&mut s, "INSERT INTO v VALUES (3, NULL)");
    execute(&mut s, "INSERT INTO v VALUES (4, 0)");
    execute(&mut s, "UPDATE v SET c = DEFAULT WHERE id = 4");
    // UPDATE does not fall through to the base default: the view column has none, so it becomes NULL.
    assert_eq!(values(&mut s), [Datum::Int4(10), Datum::Int4(10), Datum::Null, Datum::Null]);
}

#[test]
fn view_default_applies_to_insert_and_update() {
    let (_db, mut s) = setup();
    execute(&mut s, "ALTER VIEW v ALTER COLUMN c SET DEFAULT 30");
    execute(&mut s, "INSERT INTO v (id) VALUES (1)");
    execute(&mut s, "INSERT INTO v VALUES (2, 5)");
    execute(&mut s, "UPDATE v SET c = DEFAULT WHERE id = 2");
    execute(&mut s, "INSERT INTO v VALUES (3, NULL)");
    assert_eq!(values(&mut s), [Datum::Int4(30), Datum::Int4(30), Datum::Null]);
}

#[test]
fn a_view_depends_on_the_types_of_its_xmltable_columns() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE DOMAIN name_text AS text");
    execute(&mut s, "CREATE VIEW x AS SELECT 1 AS one FROM XMLTABLE('/a' PASSING '<a/>' COLUMNS x name_text) r");
    let error = s.simple_query("DROP DOMAIN name_text").expect_err("the view uses it");
    assert_eq!(error.sqlstate.code(), "2BP01");
}
