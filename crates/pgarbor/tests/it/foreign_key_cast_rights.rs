//! An UPDATE of a referencing row compares its old and new key through the implicit cast function of the key, and
//! PostgreSQL 18.7 (`ri_CompareWithCast`) checks EXECUTE on that function.

use crate::support::execute;
use pgarbor::Database;

#[test]
fn an_update_that_keeps_the_key_needs_execute_on_its_cast() {
    let db = Database::in_memory().expect("create");
    let mut s = crate::support::session(&db, "main");
    for sql in [
        "CREATE TYPE e AS ENUM ('one')",
        "CREATE FUNCTION e_to_int4(e) RETURNS int4 AS 'SELECT 1' LANGUAGE sql IMMUTABLE STRICT",
        "CREATE CAST (e AS int4) WITH FUNCTION e_to_int4(e) AS IMPLICIT",
        "REVOKE EXECUTE ON FUNCTION e_to_int4(e) FROM PUBLIC",
        "CREATE TABLE pk(id int PRIMARY KEY)",
        "CREATE TABLE fk(k e REFERENCES pk, n int)",
        "INSERT INTO pk VALUES (1)",
        "INSERT INTO fk VALUES ('one', 1)",
        "CREATE ROLE u",
        "GRANT UPDATE ON fk TO u",
    ] {
        execute(&mut s, sql);
    }
    // The owner may run the cast.
    execute(&mut s, "UPDATE fk SET n = 2");
    execute(&mut s, "SET ROLE u");
    let error = s.simple_query("UPDATE fk SET n = 3").expect_err("no EXECUTE on the cast");
    assert_eq!(error.message, "permission denied for function e_to_int4");
}
