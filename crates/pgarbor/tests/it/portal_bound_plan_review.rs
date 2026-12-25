//! A bound portal runs the plan it was bound with. PostgreSQL 18.6 plans and starts the portal in Bind
//! (`exec_bind_message`: GetCachedPlan, PortalStart) and only runs it in Execute (`exec_execute_message`),
//! so a search_path change and a new table made after Bind do not move the query to another table.

use crate::support;

use pgarbor::Database;
use support::{execute, session};

#[test]
fn an_execute_after_bind_reads_the_table_that_bind_resolved() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE SCHEMA a");
    execute(&mut s, "CREATE SCHEMA b");
    execute(&mut s, "CREATE TABLE a.t (v int)");
    execute(&mut s, "INSERT INTO a.t VALUES (1)");
    execute(&mut s, "CREATE TABLE b.t (v int)");
    execute(&mut s, "INSERT INTO b.t VALUES (2)");
    execute(&mut s, "SET search_path = a");
    execute(&mut s, "BEGIN");
    s.parse("st", "SELECT v FROM t", &[]).expect("parse");
    s.bind("p", "st", &[], &[], &[]).expect("bind");
    execute(&mut s, "SET search_path = b");
    execute(&mut s, "CREATE TABLE c (v int)");
    let out = s.execute("p", 0).expect("execute");
    // PostgreSQL: the portal reads a.t, the table its Bind resolved, and not b.t, which the search_path now names.
    assert_eq!(out.rows, vec![vec![Some(b"1".to_vec())]]);
    s.sync().expect("sync");
    execute(&mut s, "COMMIT");
}
