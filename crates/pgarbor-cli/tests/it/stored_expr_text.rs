use crate::support;
use serde_json::json;
use support::*;

#[test]
fn stored_row_casts_and_inferred_xml_names_survive_rebinding() {
    let c = Cli::new();
    c.init();
    json_ok(c.sql(
        "main",
        "CREATE TYPE z AS (x int); CREATE TABLE t(a int DEFAULT (row(1)::z).x, b int); INSERT INTO t(b) VALUES (2)",
    ));
    assert_eq!(c.rows("main", "SELECT a FROM t"), json!([[1]]));
    json_ok(c.sql("main", "CREATE VIEW v AS SELECT xmlforest(\"p:a\")::text AS x FROM (SELECT 1 AS \"p:a\") s"));
    assert_eq!(c.rows("main", "SELECT x FROM v"), json!([["<p_x003A_a>1</p_x003A_a>"]]));
}

#[test]
fn function_body_is_checked_under_its_own_search_path() {
    let c = Cli::new();
    c.init();
    json_ok(c.sql("main", "CREATE SCHEMA s; CREATE TABLE s.t(a int); INSERT INTO s.t VALUES (7)"));
    json_ok(c.sql("main", "CREATE FUNCTION f() RETURNS int LANGUAGE sql SET search_path = s AS 'SELECT a FROM t'"));
    assert_eq!(c.rows("main", "SELECT f()"), json!([[7]]));
}

#[test]
fn drop_schema_cascade_takes_policies_that_use_its_tables() {
    let c = Cli::new();
    c.init();
    json_ok(c.sql(
        "main",
        "CREATE SCHEMA s; CREATE TABLE s.allowed(a int); CREATE TABLE t(a int); \
         CREATE POLICY p ON t USING (a IN (SELECT a FROM s.allowed)); DROP SCHEMA s CASCADE",
    ));
    assert_eq!(c.rows("main", "SELECT count(*) FROM pg_policy"), json!([[0]]));
}

#[test]
fn policy_reads_the_whole_row() {
    let c = Cli::new();
    c.init();
    json_ok(c.sql("main", "CREATE TABLE t(a int); CREATE POLICY p ON t USING (t IS NOT NULL)"));
    assert_eq!(c.rows("main", "SELECT qual FROM pg_policies"), json!([["(t.* IS NOT NULL)"]]));
}

#[test]
fn policy_sub_select_reaches_the_table_past_an_alias_of_its_name() {
    let c = Cli::new();
    c.init();
    json_ok(c.sql(
        "main",
        "CREATE TABLE t(id int); CREATE TABLE u(x int); \
         CREATE POLICY p ON t USING (EXISTS (SELECT 1 FROM u t WHERE public.t.id = t.x))",
    ));
    assert_eq!(c.rows("main", "SELECT count(*) FROM pg_policies"), json!([[1]]));
}

#[test]
fn a_view_does_not_store_its_creators_policy() {
    let c = Cli::new();
    c.init();
    json_ok(c.sql(
        "main",
        "CREATE ROLE r; GRANT CREATE ON SCHEMA public TO r; CREATE TABLE t(a int); GRANT SELECT ON t TO r; \
         ALTER TABLE t ENABLE ROW LEVEL SECURITY; CREATE POLICY p ON t USING (a > 41); \
         SET ROLE r; CREATE VIEW v AS SELECT a FROM t",
    ));
    assert_eq!(c.rows("main", "SELECT position('41' IN pg_get_viewdef('v'))"), json!([[0]]));
}
