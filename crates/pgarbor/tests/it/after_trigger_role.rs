//! AFTER triggers run as the role that queued them; referential actions as the table owner.

use crate::support;

use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

#[test]
fn queued_triggers_keep_their_role() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    let owner = rows(&mut s, "SELECT current_user::text")[0][0].clone();
    for sql in [
        "CREATE ROLE a",
        "CREATE TABLE p(k int PRIMARY KEY)",
        "CREATE TABLE c(k int REFERENCES p ON DELETE CASCADE)",
        "CREATE TABLE log(who text)",
        "CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS \
         'BEGIN INSERT INTO log VALUES (current_user); RETURN NULL; END'",
        "CREATE TRIGGER d AFTER DELETE ON c FOR EACH ROW EXECUTE FUNCTION f()",
        "CREATE CONSTRAINT TRIGGER i AFTER INSERT ON p DEFERRABLE INITIALLY DEFERRED \
         FOR EACH ROW EXECUTE FUNCTION f()",
        "GRANT SELECT, INSERT, DELETE ON p TO a",
        "GRANT INSERT ON log TO a",
        "BEGIN",
        "SET ROLE a",
        "INSERT INTO p VALUES (1)",
        "RESET ROLE",
        "COMMIT",
        "INSERT INTO c VALUES (1)",
        "SET ROLE a",
        "DELETE FROM p",
        "RESET ROLE",
    ] {
        execute(&mut s, sql);
    }
    let logged = rows(&mut s, "SELECT who FROM log");
    assert_eq!(logged, vec![vec![Datum::Text("a".into())], vec![owner]]);
}
