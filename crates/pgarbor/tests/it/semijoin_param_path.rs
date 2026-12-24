//! A table is not looked up by a column of a semijoin's right side once the semijoin is done: no row has it any
//! more. PostgreSQL 18.6 returns the rows below.

use crate::support;

use pgarbor::Database;
use support::{execute, rows, session};

#[test]
fn exists_on_a_from_item_beside_a_join_to_the_target() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE b (id int PRIMARY KEY, d text)");
    execute(&mut s, "INSERT INTO b VALUES (1, 'a'), (2, 'b')");
    let exists = "EXISTS (SELECT 1 FROM b t WHERE t.id = v.id) AND b.id = v.id";
    let select = format!("SELECT b.d FROM (SELECT 2 AS id OFFSET 0) v, b WHERE {exists}");
    assert_eq!(rows(&mut s, &select).len(), 1);
    execute(&mut s, &format!("UPDATE b SET d = 'c' FROM (SELECT 2 AS id) v WHERE {exists}"));
    assert_eq!(rows(&mut s, "SELECT 1 FROM b WHERE d = 'c'").len(), 1);
    execute(&mut s, &format!("DELETE FROM b USING (SELECT 2 AS id) v WHERE {exists}"));
    assert_eq!(rows(&mut s, "SELECT * FROM b").len(), 1);
}
