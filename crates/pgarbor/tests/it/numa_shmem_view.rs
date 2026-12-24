//! `pg_shmem_allocations_numa` and `pg_get_shmem_allocations_numa()` in a build without libnuma: both
//! raise PostgreSQL 18.6's `elog(ERROR)` (SQLSTATE XX000), and `pg_numa_available()` is false.
use crate::support;
use pgarbor::Database;
use support::*;

const NUMA_ERROR: &str = "libnuma initialization failed or NUMA is not supported on this platform";

#[test]
fn numa_view_and_function_raise_the_libnuma_error() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    assert_eq!(rows(&mut s, "SELECT pg_numa_available()::text")[0][0].as_str(), Some("false"));

    let err = s.simple_query("SELECT COUNT(*) FROM pg_shmem_allocations_numa").unwrap_err();
    assert_eq!((err.sqlstate.code(), err.message.as_str()), ("XX000", NUMA_ERROR));

    let err = s.simple_query("SELECT * FROM pg_get_shmem_allocations_numa()").unwrap_err();
    assert_eq!((err.sqlstate.code(), err.message.as_str()), ("XX000", NUMA_ERROR));
}
