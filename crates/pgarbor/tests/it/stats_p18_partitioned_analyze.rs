//! PostgreSQL 18.6: ANALYZE of a partitioned table with no partitions left records zero rows and
//! clears relhassubclass (PG `ANALYZE setting relhassubclass=f for partitioning`).
use crate::support;
use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

#[test]
fn analyze_of_partitioned_table_without_partitions_records_zero_tuples() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE past_parted (i int) PARTITION BY LIST (i)");
    execute(&mut s, "CREATE TABLE past_part PARTITION OF past_parted FOR VALUES IN (1)");
    execute(&mut s, "INSERT INTO past_parted VALUES (1), (1)");
    execute(&mut s, "ANALYZE past_parted");
    let sql = "SELECT reltuples::int8, relhassubclass FROM pg_class WHERE oid = 'past_parted'::regclass";
    assert_eq!(rows(&mut s, sql), vec![vec![Datum::Int8(2), Datum::Bool(true)]]);
    execute(&mut s, "DROP TABLE past_part");
    execute(&mut s, "ANALYZE past_parted");
    assert_eq!(rows(&mut s, sql), vec![vec![Datum::Int8(0), Datum::Bool(false)]]);
}
