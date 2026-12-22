//! `SELECT` without a target list, also as what `PERFORM;` stands for, and assignment to `$n`. Expected results are
//! PostgreSQL 18.6's.

use crate::support;

use pgarbor::Database;
use support::{execute, rows, seen, session};

#[test]
fn a_select_needs_no_columns() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for (sql, count) in [
        ("SELECT", 1),
        ("SELECT ALL", 1),
        ("SELECT WHERE false", 0),
        ("SELECT UNION ALL SELECT", 2),
        ("SELECT GROUP BY ()", 1),
        ("SELECT LIMIT 0", 0),
    ] {
        let rows = rows(&mut s, sql);
        assert!(rows.len() == count && rows.iter().all(Vec::is_empty), "{sql}: {rows:?}");
    }
    assert_eq!(seen(&mut s, "SELECT 1 WHERE EXISTS (SELECT)"), "1");
    assert_eq!(seen(&mut s, "SELECT 1 AS select"), "1");
    execute(&mut s, "CREATE VIEW v AS SELECT; CREATE TABLE t(a int DEFAULT 3); INSERT INTO t SELECT");
    assert_eq!(seen(&mut s, "SELECT a, (SELECT count(*) FROM v) FROM t"), "3|1");
    let e = s.simple_query("SELECT DISTINCT").expect_err("no column to compare");
    assert_eq!(e.message, "SELECT DISTINCT must have at least one column");
    let e = s.simple_query("SELECT 1 UNION SELECT").expect_err("widths differ");
    assert_eq!(e.message, "each UNION query must have the same number of columns");
}

#[test]
fn perform_may_be_empty_and_parameters_are_variables() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE FUNCTION f(int) RETURNS int LANGUAGE plpgsql AS $$ BEGIN $1 := $1 + 1; RETURN $1; END $$;
         CREATE FUNCTION o(int, OUT int) LANGUAGE plpgsql AS $$ BEGIN $2 := $1 * 10; END $$;
         CREATE FUNCTION p() RETURNS bool LANGUAGE plpgsql AS $$ BEGIN PERFORM; RETURN found; END $$;
         CREATE FUNCTION q() RETURNS bool LANGUAGE plpgsql AS $$ BEGIN PERFORM WHERE false; RETURN found; END $$;",
    );
    assert_eq!(seen(&mut s, "SELECT f(1), o(4), p(), q()"), "2|40|t|f");
}
