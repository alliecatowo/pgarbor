//! Aggregates, cursors and concurrent index commands.

use crate::support;

use pgarbor::Database;
use support::{execute, seen, session};

#[test]
fn a_volatile_argument_is_evaluated_for_each_aggregate() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE FUNCTION add(int8, int8) RETURNS int8 LANGUAGE sql AS 'SELECT $1 + $2'",
        "CREATE FUNCTION neg(int8) RETURNS int8 LANGUAGE sql AS 'SELECT -$1'",
        "CREATE AGGREGATE a1(int8) (sfunc = add, stype = int8, initcond = '0')",
        "CREATE AGGREGATE a2(int8) (sfunc = add, stype = int8, initcond = '0', finalfunc = neg)",
        "CREATE SEQUENCE sq",
    ] {
        execute(&mut s, sql);
    }
    assert_eq!(seen(&mut s, "SELECT a1(nextval('sq')), a2(nextval('sq')) FROM generate_series(1, 3)"), "9|-12");
    assert_eq!(seen(&mut s, "SELECT currval('sq')"), "6");
}

#[test]
fn a_table_function_is_scanned_forward_only() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for from in [
        "json_table('[1,2,3]', '$[*]' COLUMNS (x int PATH '$'))",
        "xmltable('/r/x' PASSING '<r><x>1</x><x>2</x><x>3</x></r>' COLUMNS x int PATH '.')",
    ] {
        execute(&mut s, "BEGIN");
        execute(&mut s, &format!("DECLARE c CURSOR FOR SELECT * FROM {from}"));
        assert_eq!(seen(&mut s, "FETCH 2 FROM c"), "1; 2");
        assert_eq!(seen(&mut s, "FETCH BACKWARD 1 FROM c"), "55000 cursor can only scan forward", "{from}");
        execute(&mut s, "ROLLBACK");
    }
}
