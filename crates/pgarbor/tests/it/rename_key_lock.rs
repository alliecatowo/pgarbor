//! `relname` and `relnamespace` are key columns of `pg_class`: renaming a relation or moving it to another
//! schema conflicts with FOR KEY SHARE, as in PostgreSQL.
use crate::support;
use pgarbor::Database;
use support::{execute, seen, session, while_waiting};

#[test]
fn rename_and_set_schema_wait_for_for_key_share() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE a1(x int)");
    execute(&mut s, "CREATE TABLE a2(x int)");
    execute(&mut s, "CREATE SCHEMA s9");
    for (table, alter) in [("a1", "ALTER TABLE a1 RENAME TO a3"), ("a2", "ALTER TABLE a2 SET SCHEMA s9")] {
        let mut holder = session(&db, "main");
        execute(&mut holder, "BEGIN");
        execute(&mut holder, &format!("SELECT relname FROM pg_class WHERE relname = '{table}' FOR KEY SHARE"));
        while_waiting(&db, &[alter], || execute(&mut holder, "COMMIT"));
    }
    let mut holder = session(&db, "main");
    execute(&mut holder, "BEGIN");
    execute(&mut holder, "ALTER TABLE a3 RENAME TO b3");
    let query = "SELECT relname FROM pg_class WHERE relname IN ('a3', 'b3') FOR KEY SHARE";
    let got = while_waiting(&db, &[query], || execute(&mut holder, "COMMIT"));
    assert_eq!(got, [seen(&mut s, "SELECT 'b3'::name")]);
}
