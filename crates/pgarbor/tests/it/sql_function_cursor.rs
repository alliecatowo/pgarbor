//! A SQL-language function body may DECLARE a cursor with its arguments as parameters, and the cursor stays
//! in the transaction for the client to FETCH (PostgreSQL `declares_cursor` in portals.sql).
use crate::support::{execute, rows, session};
use pgarbor::Database;

#[test]
fn sql_function_declares_a_cursor_that_the_transaction_fetches() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE tcur (a text)");
    execute(&mut s, "INSERT INTO tcur VALUES ('AB1'), ('AB2'), ('XY')");
    execute(
        &mut s,
        "CREATE FUNCTION declares_cursor(text) RETURNS void AS 'DECLARE c CURSOR FOR SELECT a FROM tcur WHERE a LIKE $1;' LANGUAGE SQL",
    );
    execute(&mut s, "BEGIN");
    assert_eq!(rows(&mut s, "SELECT declares_cursor('AB%')").len(), 1);
    assert_eq!(rows(&mut s, "FETCH ALL FROM c").len(), 2);
    execute(&mut s, "COMMIT");
}
