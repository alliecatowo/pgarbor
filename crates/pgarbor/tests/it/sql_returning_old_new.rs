//! RETURNING `old` / `new`: whole rows, missing rows, joined column origins. Expected results are PostgreSQL 18.6's.
use crate::support;

use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

#[test]
fn missing_row_versions_read_as_null_in_every_form() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t(id int PRIMARY KEY, n int); CREATE VIEW v AS SELECT id, n + 1 AS m FROM t");

    let got = rows(&mut s, "INSERT INTO t VALUES (1, 2) RETURNING old IS NULL, old.id, old.tableoid, new.n");
    assert_eq!(got, vec![vec![Datum::Bool(true), Datum::Null, Datum::Null, Datum::Int4(2)]]);
    let got = rows(
        &mut s,
        "INSERT INTO t VALUES (1, 5) ON CONFLICT (id) DO UPDATE SET n = excluded.n RETURNING old.n, new.n, n",
    );
    assert_eq!(got, vec![vec![Datum::Int4(2), Datum::Int4(5), Datum::Int4(5)]]);
    // A view column computed from a row that does not exist is NULL too.
    let got = rows(&mut s, "DELETE FROM v RETURNING old.m, new.m, m");
    assert_eq!(got, vec![vec![Datum::Int4(6), Datum::Null, Datum::Int4(6)]]);
    execute(&mut s, "INSERT INTO t VALUES (3, 3)");
    let got = rows(&mut s, "UPDATE t SET n = 4 RETURNING WITH (OLD AS o, NEW AS x) o.n, x.n");
    assert_eq!(got, vec![vec![Datum::Int4(3), Datum::Int4(4)]]);
    let got = rows(&mut s, "DELETE FROM t RETURNING (old).n, new IS NULL");
    assert_eq!(got, vec![vec![Datum::Int4(4), Datum::Bool(true)]]);
}

#[test]
fn sub_query_view_columns_read_the_row_version() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE s(id int, x int); INSERT INTO s VALUES (1,10),(2,20)");
    execute(&mut s, "CREATE TABLE t(id int, a int); INSERT INTO t VALUES (1,1)");
    execute(&mut s, "CREATE VIEW v AS SELECT id, a, (SELECT x FROM s WHERE s.id = t.a) m FROM t");

    let got = rows(&mut s, "UPDATE v SET a = 2 RETURNING old.m, new.m");
    assert_eq!(got, vec![vec![Datum::Int4(10), Datum::Int4(20)]]);
    let got = rows(&mut s, "INSERT INTO v(id, a) VALUES (5, 1) RETURNING old.m");
    assert_eq!(got, vec![vec![Datum::Null]]);
    let got = rows(&mut s, "DELETE FROM v WHERE id = 5 RETURNING new.m");
    assert_eq!(got, vec![vec![Datum::Null]]);
}
