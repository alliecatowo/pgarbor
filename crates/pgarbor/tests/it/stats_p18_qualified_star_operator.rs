//! PostgreSQL 18.6: `t.*` is an operand, so an operator after it is binary (not a prefix operator
//! read from the `*`). PG: `SELECT pt.* <<< (1, 1) FROM pt` calls the record operator.
use crate::support;
use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

#[test]
fn operator_after_qualified_star_is_binary() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE pt (a int, b int)");
    execute(&mut s, "INSERT INTO pt VALUES (1, 2)");
    execute(&mut s, "CREATE FUNCTION op_leak(record, record) RETURNS bool LANGUAGE plpgsql AS 'BEGIN RETURN true; END'");
    execute(&mut s, "CREATE OPERATOR <<< (procedure = op_leak, leftarg = record, rightarg = record)");
    assert_eq!(rows(&mut s, "SELECT pt.* <<< (1, 1) FROM pt"), vec![vec![Datum::Bool(true)]]);
    assert_eq!(rows(&mut s, "SELECT count(*) FROM pt t WHERE t.* <<< (1, 1)"), vec![vec![Datum::Int8(1)]]);
}
