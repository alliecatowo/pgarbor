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

#[test]
fn index_and_identity_errors_name_what_postgresql_names() {
    let two = "CREATE TABLE t(a int UNIQUE); CREATE TABLE u(a int PRIMARY KEY)";
    fails(two, "ALTER TABLE u ADD UNIQUE USING INDEX t_a_key", "55000", "index \"t_a_key\" is already associated with a constraint");
    fails(two, "ALTER TABLE t CLUSTER ON u_pkey", "42809", "\"u_pkey\" is not an index for table \"t\"");
    fails(two, "ALTER TABLE t CLUSTER ON u", "42809", "\"u\" is not an index");
    fails(
        "CREATE TABLE p(a int PRIMARY KEY) PARTITION BY RANGE (a)",
        "ALTER TABLE p SET WITHOUT CLUSTER",
        "0A000",
        "cannot mark index clustered in partitioned table",
    );
    fails(
        "CREATE TABLE t(c int GENERATED ALWAYS AS IDENTITY)",
        "ALTER SEQUENCE t_c_seq OWNED BY NONE",
        "0A000",
        "cannot change ownership of identity sequence",
    );
    fails("CREATE TABLE t(a int)", "ALTER TABLE t ADD PRIMARY KEY (zz)", "42703", "column \"zz\" of relation \"t\" does not exist");
}

#[test]
fn an_unordered_index_checks_options_and_operator_class_before_sort_order() {
    fails(
        "CREATE TABLE t(a int)",
        "CREATE INDEX ON t USING gist (a DESC)",
        "42704",
        "data type integer has no default operator class for access method \"gist\"",
    );
    fails(
        "CREATE TABLE t(a int)",
        "CREATE INDEX ON t USING brin (a DESC) WITH (fillfactor=50)",
        "22023",
        "unrecognized parameter \"fillfactor\"",
    );
    fails("CREATE TABLE t(a int)", "CREATE INDEX ON t USING brin (a ASC)", "0A000", "access method \"brin\" does not support ASC/DESC options");
}

#[test]
fn type_names_and_replaced_view_columns_read_as_in_postgresql() {
    fails(
        "CREATE TABLE t(a int PRIMARY KEY)",
        "CREATE TABLE u(b char(3) REFERENCES t)",
        "42804",
        "foreign key constraint \"u_b_fkey\" cannot be implemented",
    );
    fails(
        "CREATE TABLE t(a char(3))",
        "CREATE INDEX ON t USING gist (a)",
        "42704",
        "data type character has no default operator class for access method \"gist\"",
    );
    fails("CREATE VIEW v AS SELECT 1 a", "CREATE OR REPLACE VIEW v AS SELECT 1 a, 2 a", "42701", "column \"a\" of relation \"v\" already exists");
    fails(
        "CREATE VIEW v AS SELECT 1 a, 2 b",
        "CREATE OR REPLACE VIEW v AS SELECT 1 b, 2 b",
        "42P16",
        "cannot change name of view column \"a\" to \"b\"",
    );
}
