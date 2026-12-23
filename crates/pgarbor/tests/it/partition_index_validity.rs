//! When the index of a partitioned table is valid, and what commands on such an index are refused. Recorded
//! from PostgreSQL 18.6.
use crate::support;
use pgarbor::Database;
use support::*;

const VALID: &str = "SELECT c.relname, i.indisvalid, coalesce(h.inhparent::regclass::text, '-') FROM pg_index i
     JOIN pg_class c ON c.oid = i.indexrelid LEFT JOIN pg_inherits h ON h.inhrelid = c.oid ORDER BY c.relname COLLATE \"C\"";

fn valid_user_indexes(s: &mut pgarbor::Session) -> String {
    seen(s, &VALID.replace(" ORDER BY", " WHERE c.oid >= 16384 AND c.relnamespace <> 99 ORDER BY"))
}

#[test]
fn attaching_again_validates_the_parents() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE p (a int, b int) PARTITION BY RANGE (a)",
        "CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (10)",
        "INSERT INTO p VALUES (1, 0)",
        "CREATE INDEX pi ON ONLY p ((a/b))",
    ] {
        execute(&mut s, sql);
    }
    assert_eq!(seen(&mut s, "CREATE INDEX CONCURRENTLY p1i ON p1 ((a/b))"), "22012 division by zero");
    execute(&mut s, "ALTER INDEX pi ATTACH PARTITION p1i");
    assert_eq!(valid_user_indexes(&mut s), "p1i|f|pi; pi|f|-");
    execute(&mut s, "DELETE FROM p");
    execute(&mut s, "REINDEX INDEX CONCURRENTLY p1i");
    assert_eq!(valid_user_indexes(&mut s), "p1i|t|pi; pi|f|-");
    execute(&mut s, "ALTER INDEX pi ATTACH PARTITION p1i");
    assert_eq!(valid_user_indexes(&mut s), "p1i|t|pi; pi|t|-");
}

#[test]
fn attach_partition_makes_an_index_in_place_of_an_invalid_one() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE p (a int) PARTITION BY RANGE (a)",
        "CREATE INDEX pi ON p (a)",
        "CREATE TABLE q (a int) PARTITION BY RANGE (a)",
        "CREATE TABLE q1 PARTITION OF q FOR VALUES FROM (1) TO (10)",
        "CREATE INDEX q_own ON ONLY q (a)",
        "ALTER TABLE p ATTACH PARTITION q FOR VALUES FROM (1) TO (100)",
    ] {
        execute(&mut s, sql);
    }
    assert_eq!(valid_user_indexes(&mut s), "pi|t|-; q1_a_idx|t|q_a_idx; q_a_idx|t|pi; q_own|f|-");
    assert_eq!(
        seen(&mut s, "ALTER TABLE pi ATTACH PARTITION q1 FOR VALUES FROM (1) TO (2)"),
        "42P17 \"pi\" is not a partitioned table"
    );
}

#[test]
fn concurrent_drop_of_a_temporary_partitioned_index_is_a_plain_one() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TEMP TABLE p (a int) PARTITION BY RANGE (a)");
    execute(&mut s, "CREATE INDEX pi ON p (a)");
    execute(&mut s, "DROP INDEX CONCURRENTLY pi");
    assert_eq!(valid_user_indexes(&mut s), "");
}
