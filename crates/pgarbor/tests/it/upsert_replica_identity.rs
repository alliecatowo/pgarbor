//! Which partitions an upsert checks for a replica identity. Values from PostgreSQL 18.6.
use crate::support;

use pgarbor::{Database, OpenOptions};
use pgarbor_types::Datum;
use support::{execute, rows, session};

#[test]
fn only_the_partition_a_row_is_routed_to_is_checked() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::create(dir.path().join("upsert.pga"), OpenOptions::default()).unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE p(a int PRIMARY KEY, b int) PARTITION BY RANGE(a);
        CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (10);
        CREATE TABLE p2 PARTITION OF p FOR VALUES FROM (10) TO (20);
        ALTER TABLE p2 REPLICA IDENTITY NOTHING;
        CREATE PUBLICATION pub FOR TABLE p WITH (publish = 'update')");
    let upsert = |values: &str| format!("INSERT INTO p {values} ON CONFLICT (a) DO UPDATE SET b = 2");
    execute(&mut s, &upsert("VALUES (1, 1)"));
    execute(&mut s, &upsert("SELECT 11, 1 WHERE false"));
    execute(&mut s, "INSERT INTO p VALUES (11, 1) ON CONFLICT (a) DO NOTHING");
    let error = s.simple_query(&upsert("VALUES (1, 1), (12, 1)")).unwrap_err();
    assert_eq!(error.message, "cannot update table \"p2\" because it does not have a replica identity and publishes updates");
    assert_eq!(rows(&mut s, "SELECT a, b FROM p ORDER BY a"), vec![
        vec![Datum::Int4(1), Datum::Int4(1)],
        vec![Datum::Int4(11), Datum::Int4(1)],
    ]);
}
