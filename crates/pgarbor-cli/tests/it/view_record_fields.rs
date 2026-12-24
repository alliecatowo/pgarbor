//! Fields of records whose structure only the query below shows; values are PostgreSQL 18.6's.
use serde_json::json;
use support::*;

use crate::support;

#[test]
fn a_field_is_found_through_sub_selects_and_with_queries() {
    let c = Cli::new();
    c.init();
    assert_eq!(
        c.rows("main", "SELECT (r).column2 FROM (SELECT r FROM (VALUES (1,2), (3,4)) r LIMIT 1) ss"),
        json!([[2]])
    );
    json_ok(c.sql(
        "main",
        "CREATE VIEW v AS WITH cte AS MATERIALIZED (SELECT r FROM (VALUES (1,2), (3,4)) r) \
         SELECT (r).column2 AS a FROM cte",
    ));
    assert_eq!(c.rows("main", "SELECT a FROM v"), json!([[2], [4]]));
    assert_eq!(c.rows("main", "SELECT (x).f2 FROM (SELECT ss.r AS x FROM (SELECT row(1,2) AS r) ss) t"), json!([[2]]));
}

#[test]
fn an_expression_in_from_is_printed_as_a_function() {
    let c = Cli::new();
    c.init();
    json_ok(c.sql("main", "CREATE VIEW v AS SELECT * FROM cast(1+2 AS int) i4, current_timestamp ct"));
    assert_eq!(
        c.rows("main", "SELECT pg_get_viewdef('v', true)"),
        json!([[" SELECT i4.i4,\n    ct.ct\n   FROM CAST(1 + 2 AS integer) i4(i4),\n    CURRENT_TIMESTAMP ct(ct);"]])
    );
}

#[test]
fn any_over_a_scalar_sub_select_keeps_its_cast() {
    let c = Cli::new();
    c.init();
    json_ok(c.sql("main", "CREATE VIEW v AS SELECT 'a'::text = ANY ((SELECT array['a']::text[])::text[]) AS c"));
    assert_eq!(
        c.rows("main", "SELECT pg_get_viewdef('v')"),
        json!([[" SELECT ('a'::text = ANY (( SELECT ARRAY['a'::text] AS \"array\")::text[])) AS c;"]])
    );
    assert_eq!(c.rows("main", "SELECT c FROM v"), json!([[true]]));
}
