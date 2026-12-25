//! Wave 3G tests: anonymous record hashing (PG 18.7 `rowtypes.c:1036`), `VACUUM FULL pg_class`
//! non-blocking lock mode, and `VACUUM (FREEZE)` after concurrent `GRANT` on `pg_database`.
use crate::support::{execute, rows, session};
use pgarbor::Database;
use pgarbor_types::Datum;

#[test]
fn hash_agg_anonymous_records_match_pg187_shape_checks() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "SET enable_sort = off");
    execute(&mut s, "SET enable_hashagg = on");

    // Shared columns agree with different column counts -> 42804.
    for sql in [
        "SELECT DISTINCT r FROM (VALUES (row(1, 2)), (row(1))) v(r)",
        "SELECT DISTINCT r FROM (VALUES (row(1)), (row(1, 2))) v(r)",
        "SELECT r, count(*) FROM (VALUES (row(1, 2)), (row(1))) v(r) GROUP BY r",
        "SELECT DISTINCT r FROM (VALUES (row(null::int, 2)), (row(null::int))) v(r)",
        "SELECT DISTINCT r FROM (VALUES (row()), (row(1))) v(r)",
        "SELECT count(DISTINCT r) FROM (VALUES (row(1, 2)), (row(1))) v(r)",
    ] {
        let err = s.simple_query(sql).expect_err(sql);
        assert_eq!(err.sqlstate.code(), "42804", "{sql}: {err:?}");
        assert_eq!(
            err.message,
            "cannot compare record types with different numbers of columns",
            "{sql}"
        );
    }

    // Shared columns agree with dissimilar types -> 42804.
    let err = s
        .simple_query("SELECT DISTINCT r FROM (VALUES (row(1, 2)), (row(1, 'a'::text))) v(r)")
        .expect_err("dissimilar types");
    assert_eq!(err.sqlstate.code(), "42804");
    assert_eq!(
        err.message,
        "cannot compare dissimilar column types integer and text at record column 2"
    );

    // Shared columns disagree -> no error, distinct groups returned.
    for sql in [
        "SELECT DISTINCT r FROM (VALUES (row(1, 2)), (row(2))) v(r)",
        "SELECT DISTINCT r FROM (VALUES (row(null::int, 2)), (row(1))) v(r)",
        "SELECT DISTINCT r FROM (VALUES (row(1, 2)), (row(2, 'a'::text))) v(r)",
    ] {
        let got = rows(&mut s, sql);
        assert_eq!(got.len(), 2, "{sql}: {got:?}");
    }

    // Equal empty records collapse to a single group.
    assert_eq!(
        rows(&mut s, "SELECT count(*) FROM (SELECT DISTINCT r FROM (VALUES (row()), (row())) v(r)) q"),
        vec![vec![Datum::Int8(1)]]
    );
}

#[test]
fn vacuum_full_pg_class_does_not_take_access_exclusive() {
    let db = Database::in_memory().expect("database");
    let mut s1 = session(&db, "main");
    let mut s2 = session(&db, "main");
    execute(&mut s1, "BEGIN");
    execute(&mut s1, "SELECT count(*) FROM pg_class");
    execute(&mut s2, "VACUUM FULL pg_class");
    execute(&mut s1, "COMMIT");
    assert!(!rows(&mut s2, "SELECT oid FROM pg_class WHERE oid = 1259").is_empty());
}

#[test]
fn vacuum_freeze_after_concurrent_database_grant_keeps_datfrozenxid_monotonic() {
    let db = Database::in_memory().expect("database");
    let mut s1 = session(&db, "main");
    let mut s2 = session(&db, "main");
    let mut s3 = session(&db, "main");
    execute(&mut s1, "CREATE ROLE w3_temp_grantee");
    execute(&mut s3, "CREATE TEMP TABLE frozen_witness (x xid)");
    execute(
        &mut s3,
        "INSERT INTO frozen_witness SELECT datfrozenxid FROM pg_database WHERE datname = current_catalog",
    );
    execute(&mut s1, "BEGIN");
    execute(&mut s1, "GRANT TEMP ON DATABASE postgres TO w3_temp_grantee");
    execute(&mut s1, "COMMIT");
    execute(&mut s2, "VACUUM (FREEZE)");
    let retreated = rows(
        &mut s3,
        "SELECT 'datfrozenxid retreated' FROM pg_database \
         WHERE datname = current_catalog \
           AND age(datfrozenxid) > (SELECT min(age(x)) FROM frozen_witness)",
    );
    assert!(retreated.is_empty(), "expected no retreat, got {retreated:?}");
}
