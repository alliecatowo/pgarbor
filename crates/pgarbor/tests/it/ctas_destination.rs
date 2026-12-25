//! What a volatile function sees of the table `CREATE TABLE AS` is filling. Values from PostgreSQL 18.6.
use crate::support;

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

#[test]
fn explain_analyze_runs_the_query_before_the_destination_exists() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::create(dir.path().join("ctas.pga"), OpenOptions::default()).unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE src (x int)");
    execute(&mut s, "INSERT INTO src VALUES (1), (2)");

    for kind in ["TABLE", "MATERIALIZED VIEW"] {
        execute(&mut s, &format!("EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF) CREATE {kind} dest AS SELECT x, (SELECT count(*)::int FROM pg_class WHERE relname = 'dest') seen FROM src"));
        assert_eq!(rows(&mut s, "SELECT x, seen FROM dest ORDER BY x"), pairs(&[(1, 0), (2, 0)]), "{kind}");
        execute(&mut s, &format!("DROP {kind} dest"));
    }
}
