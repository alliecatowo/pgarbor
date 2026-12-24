//! A view over a function that returns a table's row type keeps the columns it reads, also behind one
//! the table has dropped. Messages are PostgreSQL 18.7's.

use crate::support;

use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

#[test]
fn a_column_behind_a_dropped_one_cannot_be_dropped_from_under_a_view() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (f1 text, f2 text, f3 text, f4 text)");
    execute(&mut s, "ALTER TABLE t DROP COLUMN f2");
    execute(&mut s, "CREATE FUNCTION g() RETURNS SETOF t LANGUAGE sql STABLE AS 'SELECT * FROM t'");
    execute(&mut s, "CREATE VIEW v AS SELECT x.* FROM g() x");
    for column in ["f3", "f4"] {
        let error = s.simple_query(&format!("ALTER TABLE t DROP COLUMN {column}")).expect_err("in use");
        assert_eq!(error.message, format!("cannot drop column {column} of table t because other objects depend on it"));
        assert_eq!(error.detail.as_deref(), Some(format!("view v depends on column {column} of table t").as_str()));
    }
}

#[test]
fn a_view_stays_readable_after_a_column_it_does_not_read_is_dropped() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (f1 int, f2 int, f3 int, f4 int)");
    execute(&mut s, "INSERT INTO t VALUES (1, 2, 3, 4)");
    execute(&mut s, "CREATE FUNCTION g() RETURNS SETOF t LANGUAGE sql STABLE AS 'SELECT * FROM t'");
    execute(&mut s, "CREATE VIEW v AS SELECT x.f1, x.f4 FROM g() x");
    for (column, list) in [("f3", "f1, f2, f4"), ("f2", "f1, f4")] {
        execute(&mut s, &format!("ALTER TABLE t DROP COLUMN {column}"));
        assert_eq!(rows(&mut s, "SELECT * FROM v"), vec![vec![Datum::Int4(1), Datum::Int4(4)]]);
        let want = format!(" SELECT f1,\n    f4\n   FROM g() x({list});");
        assert_eq!(rows(&mut s, "SELECT pg_get_viewdef('v', true)"), vec![vec![Datum::Text(want.into())]]);
    }
}
