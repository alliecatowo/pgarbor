//! DDL behavior found by comparing generated statements with PostgreSQL 18.6.

use crate::support;
use serde_json::json;
use support::*;

#[test]
fn a_view_that_reads_itself_is_not_updatable_and_does_not_break_the_catalog() {
    let c = Cli::new();
    c.init();
    json_ok(c.sql(
        "main",
        "CREATE TABLE t(a int); CREATE VIEW v AS SELECT a FROM t; CREATE OR REPLACE VIEW v AS SELECT a FROM v",
    ));
    assert_eq!(
        c.rows("main", "SELECT is_updatable, is_insertable_into FROM information_schema.views WHERE table_name = 'v'"),
        json!([["NO", "NO"]])
    );
    assert_eq!(c.rows("main", "SELECT pg_relation_is_updatable('v', true)"), json!([[0]]));
}

#[test]
fn view_column_usage_lists_columns_read_from_another_view() {
    let c = Cli::new();
    c.init();
    json_ok(c.sql("main", "CREATE TABLE t(a int); CREATE VIEW v AS SELECT a FROM t; CREATE VIEW w AS SELECT a FROM v"));
    assert_eq!(
        c.rows(
            "main",
            "SELECT view_name, table_name, column_name FROM information_schema.view_column_usage \
             WHERE view_schema = 'public' ORDER BY 1",
        ),
        json!([["v", "t", "a"], ["w", "v", "a"]])
    );
}

#[test]
fn dropping_an_included_column_drops_the_constraint_and_its_index() {
    let c = Cli::new();
    c.init();
    json_ok(c.sql(
        "main",
        "CREATE TABLE t(a int, g int, CONSTRAINT k UNIQUE (g) INCLUDE (a)); ALTER TABLE t DROP COLUMN a",
    ));
    assert_eq!(c.rows("main", "SELECT count(*) FROM pg_constraint WHERE conrelid = 't'::regclass"), json!([[0]]));
    assert_eq!(c.rows("main", "SELECT count(*) FROM pg_indexes WHERE tablename = 't'"), json!([[0]]));
}

#[test]
fn cascading_a_partition_key_type_drops_the_partitioned_table() {
    let c = Cli::new();
    c.init();
    json_ok(c.sql(
        "main",
        "CREATE TYPE ct AS (x int); CREATE TABLE t(g ct, e int) PARTITION BY LIST (g); \
         CREATE TABLE t1 PARTITION OF t DEFAULT; DROP TYPE ct CASCADE",
    ));
    assert_eq!(c.rows("main", "SELECT count(*) FROM pg_class WHERE relname IN ('t', 't1')"), json!([[0]]));
}

#[test]
fn retyping_a_column_reports_why_its_check_no_longer_parses() {
    let c = Cli::new();
    c.init();
    json_ok(c.sql("main", "CREATE TABLE t(g int CHECK (abs(g) < 1000))"));
    sqlstate(c.sql("main", "ALTER TABLE t ALTER COLUMN g TYPE varchar(20)"), "42883");
}

#[test]
fn a_partitions_own_index_constraint_can_be_renamed() {
    let c = Cli::new();
    c.init();
    json_ok(c.sql(
        "main",
        "CREATE TABLE p(a int UNIQUE, b int CHECK (b > 0)) PARTITION BY RANGE (a); \
         CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (10); ALTER TABLE p1 RENAME CONSTRAINT p1_a_key TO k",
    ));
    assert_eq!(c.rows("main", "SELECT indexname FROM pg_indexes WHERE tablename = 'p1'"), json!([["k"]]));
    sqlstate(c.sql("main", "ALTER TABLE p1 RENAME CONSTRAINT p_b_check TO z"), "42P16");
}

#[test]
fn a_view_of_a_table_without_columns_has_none() {
    let c = Cli::new();
    c.init();
    json_ok(c.sql("main", "CREATE TABLE t0(a int); ALTER TABLE t0 DROP COLUMN a; CREATE VIEW v AS SELECT * FROM t0"));
    assert_eq!(c.rows("main", "SELECT relnatts FROM pg_class WHERE relname = 'v'"), json!([[0]]));
}

#[test]
fn a_domain_over_an_array_type_accepts_null() {
    let c = Cli::new();
    c.init();
    json_ok(c.sql("main", "CREATE DOMAIN d AS int[] NULL"));
    assert_eq!(c.rows("main", "SELECT typnotnull FROM pg_type WHERE typname = 'd'"), json!([[false]]));
}

#[test]
fn add_column_if_not_exists_skips_the_constraints_of_an_existing_column() {
    let c = Cli::new();
    c.init();
    json_ok(c.sql(
        "main",
        "CREATE TABLE t(o int); ALTER TABLE t ADD COLUMN IF NOT EXISTS o boolean DEFAULT true CHECK (o::text <> '')",
    ));
    assert_eq!(c.rows("main", "SELECT count(*) FROM pg_constraint WHERE conrelid = 't'::regclass"), json!([[0]]));
}

#[test]
fn an_expression_index_is_named_after_what_its_expression_would_be_called() {
    let c = Cli::new();
    c.init();
    json_ok(c.sql(
        "main",
        "CREATE TABLE t(f int); CREATE INDEX ON t((f::text)); CREATE INDEX ON t((coalesce(f, 0))); \
         CREATE INDEX ON t((f + 1))",
    ));
    assert_eq!(
        c.rows("main", "SELECT indexname FROM pg_indexes WHERE tablename = 't' ORDER BY 1"),
        json!([["t_coalesce_idx"], ["t_expr_idx"], ["t_f_idx"]])
    );
}

#[test]
fn partitioned_tables_and_indexes_refuse_persistence_and_storage_parameters() {
    let c = Cli::new();
    c.init();
    json_ok(c.sql("main", "CREATE TABLE t(a int PRIMARY KEY) PARTITION BY RANGE (a)"));
    sqlstate(c.sql("main", "ALTER TABLE t SET UNLOGGED"), "42809");
    sqlstate(c.sql("main", "ALTER TABLE t SET (fillfactor = 70)"), "42809");
    sqlstate(c.sql("main", "ALTER INDEX t_pkey SET (fillfactor = 60)"), "42809");
    sqlstate(c.sql("main", "ALTER INDEX t_pkey RESET (fillfactor)"), "42809");
    json_ok(c.sql("main", "ALTER TABLE t RESET (fillfactor)"));
}

#[test]
fn a_schema_qualified_column_reference_in_a_table_expression_reads_that_table() {
    let c = Cli::new();
    c.init();
    json_ok(c.sql(
        "main",
        "CREATE TABLE public.t(a int, b int generated always as (public.t.a * 2) stored); \
         CREATE INDEX ON t ((public.t.a + 1)); CREATE TABLE u(a int, CHECK (public.u.a > 0))",
    ));
    json_ok(c.sql("main", "INSERT INTO t(a) VALUES (2)"));
    assert_eq!(c.rows("main", "SELECT a, b FROM t"), json!([[2, 4]]));
}

#[test]
fn a_partitioned_unique_key_error_comes_before_a_missing_reference_target() {
    let c = Cli::new();
    c.init();
    let out = c.sql("main", "CREATE TABLE p(a int REFERENCES nope, b int PRIMARY KEY) PARTITION BY RANGE(a)");
    code(&out, 1);
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        report["statements"][0]["error"]["message"],
        "unique constraint on partitioned table must include all partitioning columns",
        "{report}"
    );
}

#[test]
fn a_partitioned_table_checks_the_named_index_before_refusing_using_index() {
    let c = Cli::new();
    c.init();
    json_ok(c.sql(
        "main",
        "CREATE TABLE pt(a int, b int) PARTITION BY RANGE(a); CREATE INDEX pti ON pt(b)",
    ));
    sqlstate(c.sql("main", "ALTER TABLE pt ADD PRIMARY KEY USING INDEX nosuch"), "42704");
    sqlstate(c.sql("main", "ALTER TABLE pt ADD PRIMARY KEY USING INDEX pti"), "42809");
}
