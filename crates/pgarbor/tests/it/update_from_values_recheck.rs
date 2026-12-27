//! Under READ COMMITTED an UPDATE joined to a VALUES list checks a row changed meanwhile again.
use crate::support;
use pgarbor::Database;
use support::{execute, seen, session, while_waiting};

#[test]
fn the_join_is_rechecked_on_the_latest_row() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE a(id int PRIMARY KEY, v int, k int)");
    execute(&mut s, "INSERT INTO a SELECT g, 0, 0 FROM generate_series(1, 5) g");
    let mut holder = session(&db, "main");
    execute(&mut holder, "BEGIN");
    execute(&mut holder, "UPDATE a SET v = 1 WHERE id = 1");
    let update = "UPDATE a SET v = a.v + x.d FROM (VALUES (1, 100), (2, 200)) x(i, d) WHERE a.id = x.i AND a.v = 0 RETURNING a.id";
    let got = while_waiting(&db, &[update], || execute(&mut holder, "COMMIT"));
    assert_eq!(got, ["2"]);
    assert_eq!(seen(&mut s, "SELECT v FROM a WHERE id IN (1, 2) ORDER BY id"), "1; 200");
}
