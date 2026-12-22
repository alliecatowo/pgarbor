//! Output arguments of PL/pgSQL CALL. Expected errors were taken from PostgreSQL 18.6.

use pgarbor::Database;
use crate::support::{execute, session};

#[test]
fn call_rejects_targets_that_cannot_be_assigned() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE PROCEDURE p(IN a int, OUT b int) LANGUAGE plpgsql AS $$ BEGIN b := a; END $$");
    execute(&mut s, "CREATE PROCEDURE u(INOUT int, OUT int) LANGUAGE plpgsql AS $$ BEGIN $1 := 1; $2 := 2; END $$");
    for (body, code, message) in [
        ("DECLARE x CONSTANT int := 0; BEGIN CALL p(1, x); END", "22005", "variable \"x\" is declared CONSTANT"),
        (
            "DECLARE x int; BEGIN CALL u(x, 5); END",
            "42601",
            "procedure parameter 2 is an output parameter but corresponding argument is not writable",
        ),
        (
            "BEGIN CALL p(1, 2); END",
            "42601",
            "procedure parameter \"b\" is an output parameter but corresponding argument is not writable",
        ),
    ] {
        let err = s.simple_query(&format!("DO $$ {body} $$")).expect_err(body);
        assert_eq!((err.sqlstate.code(), err.message.as_str()), (code, message), "{body}");
    }
}
