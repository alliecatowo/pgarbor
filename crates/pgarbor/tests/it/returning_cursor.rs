//! A cursor over a query that changes data. Values from PostgreSQL 18.6.
use crate::support;

use pgarbor::{Database, OpenOptions};
use pgarbor_types::Datum;
use support::{execute, rows, session};

#[test]
fn first_motion_runs_the_whole_statement_and_keeps_its_place() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::create(dir.path().join("cursor.pga"), OpenOptions::default()).unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t(v int); CREATE TABLE seen(n int, v int)");
    execute(
        &mut s,
        "DO $$DECLARE c refcursor; n int; a int; BEGIN
           OPEN c SCROLL FOR INSERT INTO t VALUES (1),(2),(3) RETURNING v;
           MOVE FORWARD 0 IN c; SELECT count(*) INTO n FROM t;
           FETCH c INTO a; INSERT INTO seen VALUES (n, a);
           FETCH LAST FROM c INTO a; INSERT INTO seen VALUES (n, a);
         END$$",
    );
    assert_eq!(
        rows(&mut s, "SELECT n, v FROM seen ORDER BY v"),
        vec![vec![Datum::Int4(3), Datum::Int4(1)], vec![Datum::Int4(3), Datum::Int4(3)]]
    );
}
