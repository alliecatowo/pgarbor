use crate::support;
use pgarbor::Database;
use support::{execute, rows, session};

fn fails(s: &mut pgarbor::Session, sql: &str, code: &str, message: &str) {
    let e = s.simple_query(sql).unwrap_err();
    assert_eq!((e.sqlstate.code(), e.message.as_str()), (code, message), "{sql}");
}

/// PostgreSQL 18 with a DO INSTEAD rule whose action is VALUES: the WITH list runs once, inside the action.
#[test]
fn data_modifying_with_runs_once_in_a_values_rule_action() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TEMP TABLE bug6051 AS SELECT i FROM generate_series(1, 3) i");
    execute(&mut s, "CREATE TEMP TABLE bug6051_2 (i int)");
    execute(&mut s, "CREATE RULE bug6051_ins AS ON INSERT TO bug6051 DO INSTEAD INSERT INTO bug6051_2 VALUES(NEW.i)");
    execute(&mut s, "WITH t1 AS ( DELETE FROM bug6051 RETURNING * ) INSERT INTO bug6051 SELECT * FROM t1");
    assert!(rows(&mut s, "SELECT * FROM bug6051").is_empty());
    assert_eq!(rows(&mut s, "SELECT * FROM bug6051_2").len(), 3);

    // INSERT ... SELECT rule actions cannot take a WITH list that has a data-modifying statement.
    execute(&mut s, "CREATE OR REPLACE RULE bug6051_ins AS ON INSERT TO bug6051 DO INSTEAD INSERT INTO bug6051_2 SELECT NEW.i");
    fails(
        &mut s,
        "WITH t1 AS ( DELETE FROM bug6051 RETURNING * ) INSERT INTO bug6051 SELECT * FROM t1",
        "0A000",
        "INSERT ... SELECT rule actions are not supported for queries having data-modifying statements in WITH",
    );
}

/// PostgreSQL 18: DEFAULT VALUES through a rule leaves an identity column GENERATED ALWAYS to its sequence.
#[test]
fn default_values_through_rules_leave_generated_always_identity_alone() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TEMP TABLE id_alw1 (i int GENERATED ALWAYS AS IDENTITY)");
    execute(&mut s, "CREATE TEMP TABLE id_alw2 (i int GENERATED ALWAYS AS IDENTITY)");
    execute(&mut s, "CREATE TEMP VIEW id_alw2_view AS SELECT * FROM id_alw2");
    execute(&mut s, "CREATE TEMP TABLE id_alw3 (i int GENERATED ALWAYS AS IDENTITY)");
    execute(
        &mut s,
        "CREATE RULE id_alw3_ins AS ON INSERT TO id_alw3 DO INSTEAD \
         WITH t1 AS (INSERT INTO id_alw1 DEFAULT VALUES RETURNING i) \
         INSERT INTO id_alw2_view DEFAULT VALUES RETURNING i",
    );
    execute(&mut s, "CREATE TEMP VIEW id_alw3_view AS SELECT * FROM id_alw3");
    execute(&mut s, "CREATE TEMP TABLE id_alw4 (i int GENERATED ALWAYS AS IDENTITY)");
    assert_eq!(
        rows(
            &mut s,
            "WITH t4 AS (INSERT INTO id_alw4 DEFAULT VALUES RETURNING i) \
             INSERT INTO id_alw3_view DEFAULT VALUES RETURNING i"
        )
        .len(),
        1
    );
    assert_eq!(rows(&mut s, "SELECT * FROM id_alw1").len(), 1);
    assert_eq!(rows(&mut s, "SELECT * FROM id_alw2").len(), 1);
    assert!(rows(&mut s, "SELECT * FROM id_alw3").is_empty());
    assert_eq!(rows(&mut s, "SELECT * FROM id_alw4").len(), 1);
}

/// PostgreSQL 18: a sub-select in an unread output of a sub-query is not computed, so its error never happens.
#[test]
fn unread_sub_select_output_is_not_evaluated() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TEMP TABLE int8_tbl (q1 int8, q2 int8)");
    execute(
        &mut s,
        "INSERT INTO int8_tbl VALUES (123, 456), (123, 4567890123456789), (4567890123456789, 123), \
         (4567890123456789, 4567890123456789), (4567890123456789, -4567890123456789)",
    );
    let got = rows(
        &mut s,
        "SELECT q1 FROM (WITH t_cte AS (SELECT * FROM int8_tbl t) \
         SELECT q1, (SELECT q2 FROM t_cte WHERE t_cte.q1 = i8.q1) AS t_sub FROM int8_tbl i8) ss",
    );
    assert_eq!(got.len(), 5);
}

/// PostgreSQL 18: an operator error is placed on the operator, also when the left operand is a column.
#[test]
fn operator_error_points_at_the_operator() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let sql = "select n+1 from (select 'x'::text n) t";
    let e = s.simple_query(sql).unwrap_err();
    assert_eq!((e.sqlstate.code(), e.message.as_str()), ("42883", "operator does not exist: text + integer"));
    assert_eq!(e.position, Some(sql.find('+').unwrap() as u32 + 1));
}

/// PostgreSQL 18: a recursive query's ORDER BY sub-select is located at its opening parenthesis.
#[test]
fn recursive_order_by_sub_select_is_located_at_its_parenthesis() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let sql = "WITH RECURSIVE x(n) AS (\n  SELECT 0 UNION SELECT 1\n  ORDER BY (SELECT n FROM x))\n\tSELECT * FROM x;";
    let e = s.simple_query(sql).unwrap_err();
    assert_eq!(e.sqlstate.code(), "0A000");
    assert_eq!(e.message, "ORDER BY in a recursive query is not implemented");
    assert_eq!(e.position, Some(sql.find("(SELECT n FROM x)").unwrap() as u32 + 1));
}
