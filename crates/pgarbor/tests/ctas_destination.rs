//! What a volatile function sees of the table `CREATE TABLE AS` is filling. Values from PostgreSQL 18.6.
mod support;

use pgarbor::{Database, OpenOptions};
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn pairs(values: &[(i32, i32)]) -> Vec<Vec<Datum>> {
    values.iter().map(|&(a, b)| vec![Datum::Int4(a), Datum::Int4(b)]).collect()
}

#[test]
fn volatile_functions_see_the_destination_and_its_rows_so_far() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::create(dir.path().join("ctas.pga"), OpenOptions::default()).unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE FUNCTION cnt() RETURNS int LANGUAGE plpgsql AS $$DECLARE n int; BEGIN SELECT count(*) INTO n FROM public.dest; RETURN n; END$$");

    execute(&mut s, "CREATE TABLE dest AS SELECT g, cnt() c FROM generate_series(1,3) g");
    assert_eq!(rows(&mut s, "SELECT g, c FROM dest ORDER BY g"), pairs(&[(1, 0), (2, 1), (3, 2)]));
    execute(&mut s, "DROP TABLE dest");

    // The query's own catalog scans do not see the table.
    execute(&mut s, "CREATE TABLE dest AS SELECT (SELECT count(*)::int FROM pg_class WHERE relname = 'dest') a, (SELECT count(*)::int FROM pg_class WHERE relname = 'dest' AND cnt() >= 0) b");
    assert_eq!(rows(&mut s, "SELECT a, b FROM dest"), pairs(&[(0, 0)]));
    execute(&mut s, "DROP TABLE dest");

    // A materialized view is filled as by REFRESH: functions read its old contents.
    execute(&mut s, "CREATE MATERIALIZED VIEW dest AS SELECT g, cnt() c FROM generate_series(1,3) g");
    assert_eq!(rows(&mut s, "SELECT g, c FROM dest ORDER BY g"), pairs(&[(1, 0), (2, 0), (3, 0)]));
    execute(&mut s, "REFRESH MATERIALIZED VIEW dest");
    assert_eq!(rows(&mut s, "SELECT g, c FROM dest ORDER BY g"), pairs(&[(1, 3), (2, 3), (3, 3)]));
}
