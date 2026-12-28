//! CREATE INDEX on a partitioned table needs CREATE on a partition's schema only where that partition gets a
//! new index; a partition that already has a matching index adopts it (PostgreSQL `DefineIndex`,
//! `check_rights`). Results are PostgreSQL 18.6's.

use crate::support;

use pgarbor::{Database, OpenOptions, Session};
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn one(s: &mut Session, sql: &str) -> Datum {
    rows(s, sql).remove(0).remove(0)
}

#[test]
fn partition_with_a_matching_index_needs_no_create_on_its_schema() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::create(&dir.path().join("partition_index_rights.pga"), OpenOptions::default()).unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE ROLE r; CREATE SCHEMA s1; CREATE SCHEMA s2");
    execute(&mut s, "GRANT USAGE ON SCHEMA s1 TO r; GRANT USAGE ON SCHEMA s2 TO r; GRANT CREATE ON SCHEMA s1 TO r");
    execute(&mut s, "CREATE TABLE s1.p (a int, b int) PARTITION BY RANGE (a)");
    execute(&mut s, "CREATE TABLE s2.c1 (a int, b int); CREATE TABLE s2.c2 (a int, b int)");
    execute(
        &mut s,
        "ALTER TABLE s1.p ATTACH PARTITION s2.c1 FOR VALUES FROM (0) TO (10); \
         ALTER TABLE s1.p ATTACH PARTITION s2.c2 FOR VALUES FROM (10) TO (20)",
    );
    execute(&mut s, "ALTER TABLE s1.p OWNER TO r; ALTER TABLE s2.c1 OWNER TO r; ALTER TABLE s2.c2 OWNER TO r");
    execute(&mut s, "CREATE INDEX c1_a ON s2.c1 (a); CREATE INDEX c2_a ON s2.c2 (a)");
    let partition_indexes = "SELECT count(*)::text FROM pg_index WHERE indrelid IN ('s2.c1'::regclass, 's2.c2'::regclass)";

    // Both partitions adopt their matching index: no CREATE on s2 is needed, and nothing new is built there.
    execute(&mut s, "SET ROLE r; CREATE INDEX ON s1.p (a); RESET ROLE");
    assert_eq!(one(&mut s, partition_indexes), Datum::text("2"));

    // A partition without a matching index gets a new one, which needs CREATE on s2 (42501).
    execute(&mut s, "SET ROLE r");
    let e = s.simple_query("CREATE INDEX ON s1.p (b)").expect_err("CREATE INDEX ON s1.p (b)");
    assert_eq!((e.sqlstate.code().to_string(), e.message.clone()), ("42501".to_string(), "permission denied for schema s2".to_string()));
    execute(&mut s, "RESET ROLE");
    assert_eq!(one(&mut s, partition_indexes), Datum::text("2"));
}
