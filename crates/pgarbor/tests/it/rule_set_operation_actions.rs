//! Set-operation rule actions and duplicate assignments in stored rule actions. PostgreSQL 18.6
//! refuses a set-operation action that a condition would have to join (`AddQual` and
//! `rewriteRuleAction`), refuses a member that refers to OLD or NEW when the rule is created
//! (`transformSetOperationTree`), and stores a repeated SET column, raising it only when the action runs.

use crate::support;

use pgarbor::Database;
use support::{execute, seen, session};

const CONDITIONAL: &str = "0A000 conditional UNION/INTERSECT/EXCEPT statements are not implemented";

#[test]
fn a_set_operation_action_is_refused_under_a_condition_and_left_out_of_the_join_otherwise() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE st (a int)");
    execute(&mut s, "INSERT INTO st VALUES (1), (2), (3)");
    execute(&mut s, "CREATE RULE s_also AS ON DELETE TO st DO ALSO (SELECT 1 UNION SELECT 2)");
    execute(&mut s, "CREATE RULE s_instead AS ON UPDATE TO st DO INSTEAD (SELECT 7 UNION SELECT 8)");
    assert_eq!(seen(&mut s, "DELETE FROM st WHERE a = 2"), CONDITIONAL);
    assert_eq!(seen(&mut s, "UPDATE st SET a = 5 WHERE a = 3"), CONDITIONAL);
    assert_eq!(seen(&mut s, "SELECT count(*) FROM st"), "3");
    // Without a condition the action runs as it is, once for the statement.
    execute(&mut s, "DELETE FROM st");
    assert_eq!(seen(&mut s, "SELECT count(*) FROM st"), "0");
}

#[test]
fn a_set_operation_action_that_refers_to_old_is_refused_when_created() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE st (a int)");
    assert_eq!(
        seen(&mut s, "CREATE RULE s_also_ref AS ON DELETE TO st DO ALSO (SELECT OLD.a UNION SELECT 9)"),
        "0A000 UNION/INTERSECT/EXCEPT member statement cannot refer to other relations of same query level"
    );
}

#[test]
fn an_insert_set_operation_action_runs_once_for_a_single_row() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE SEQUENCE sq2");
    execute(&mut s, "CREATE TABLE t (a int)");
    execute(&mut s, "CREATE RULE r_ins AS ON INSERT TO t DO ALSO (SELECT nextval('sq2') UNION SELECT 2)");
    execute(&mut s, "INSERT INTO t VALUES (1)");
    // Oracle: last_value is 1 after one row, and several rows are refused.
    assert_eq!(seen(&mut s, "SELECT last_value FROM sq2"), "1");
    assert_eq!(seen(&mut s, "INSERT INTO t VALUES (2), (3)"), CONDITIONAL);
    assert_eq!(seen(&mut s, "INSERT INTO t SELECT 4"), CONDITIONAL);
}

#[test]
fn a_stored_rule_action_may_repeat_a_column_until_it_runs() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE dpt AS (x int, y int)");
    execute(&mut s, "CREATE TABLE dtab (id int, a dpt)");
    execute(&mut s, "INSERT INTO dtab VALUES (1, ROW(0, 0)::dpt)");
    execute(
        &mut s,
        "CREATE RULE d3 AS ON DELETE TO dtab DO ALSO UPDATE dtab SET a.x = 3, a = ROW(1, 2)::dpt WHERE id = OLD.id",
    );
    assert_eq!(seen(&mut s, "UPDATE dtab SET a.x = 3, a = ROW(1, 2)::dpt WHERE id = 1"), "42601 multiple assignments to same column \"a\"");
    assert_eq!(seen(&mut s, "DELETE FROM dtab WHERE id = 1"), "42601 multiple assignments to same column \"a\"");
}
