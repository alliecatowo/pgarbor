//! DDL error codes, texts and check order that differed from PostgreSQL 18.6.
use crate::support::*;
use pgarbor::Database;

/// Runs `setup`, then expects `sql` to fail with this SQLSTATE and message.
fn fails(setup: &str, sql: &str, code: &str, message: &str) {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, setup);
    let error = s.simple_query(sql).expect_err(sql);
    assert_eq!((error.sqlstate.code(), error.message.as_str()), (code, message), "{sql}");
}

#[test]
fn alter_column_checks_the_column_before_its_new_definition() {
    fails(
        "CREATE TABLE t(a int) PARTITION BY RANGE (a)",
        "ALTER TABLE t ALTER COLUMN a TYPE uuid",
        "42P16",
        "cannot alter column \"a\" because it is part of the partition key of relation \"t\"",
    );
    fails(
        "CREATE TABLE t(e interval)",
        "ALTER TABLE t ALTER COLUMN e SET EXPRESSION AS (1)",
        "55000",
        "column \"e\" of relation \"t\" is not a generated column",
    );
}

#[test]
fn a_partitioned_table_checks_its_keys_before_its_foreign_keys() {
    fails(
        "CREATE TABLE r(x int)",
        "CREATE TABLE t(a int, b int, UNIQUE (b), FOREIGN KEY (a) REFERENCES r) PARTITION BY RANGE (a)",
        "0A000",
        "unique constraint on partitioned table must include all partitioning columns",
    );
}
